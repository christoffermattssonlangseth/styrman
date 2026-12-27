//! Idle-session context/cost warnings and cache-aware prompt delivery.
use super::{Daemon, notes};
use crate::prompts::{Delivery, QueuedPrompt};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};
use styr_core::{
    SessionStatus,
    event::{EventKind, EventSource, Level, now_ms},
    ids::{AgentKind, NativeSessionRef, SessionId},
    ipc::{SessionSummary, SessionUpdate},
    usage::{CacheOffer, LongSession, Tokens},
};

const CACHE_DECISION_MS: i64 = 120_000;
const CONFIG_FILE: &str = "long-session.toml";
/// A dismissed context warning stays quiet until the context has grown this
/// many percentage points of the window past where it was dismissed.
const DISMISS_STEP_POINTS: f64 = 20.;
/// A dismissal never silences context warnings past this share of the window.
const DISMISS_MAX_PCT: f64 = 95.;
/// A Lead restarts itself at least once a day (docs/lead.md rule 7). Fixed in
/// code, not a setting.
const DAILY_RESTART_MS: i64 = 24 * 60 * 60 * 1000;
pub(crate) const DAILY_SINCE_KEY: &str = "daily_restart_since.";
const DAILY_RESTART_KEY: &str = "daily_restart.";
const DAILY_RESTART_PROMPT: &str = "Daily restart: update lead/notes.md, then run `styr fresh <your id>` and end your turn.";

/// The time a daily-restart marker was written: `<ms>-<nonce>`.
fn marker_time(marker: &str) -> Option<i64> {
    marker.split('-').next()?.parse().ok()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
struct Config {
    context_percent: f64,
    cost_per_turn: f64,
    large_context_tokens: u64,
    claude_cache_minutes: u64,
    codex_cache_minutes: u64,
    windows: BTreeMap<String, u64>,
}
impl Default for Config {
    fn default() -> Self {
        Self {
            context_percent: 60.,
            cost_per_turn: 2.00,
            large_context_tokens: 50_000,
            claude_cache_minutes: 5,
            codex_cache_minutes: 5,
            windows: [
                ("claude-opus", 200_000),
                ("claude-sonnet", 200_000),
                ("claude-haiku", 200_000),
                // The 5.x families and Fable/Mythos have a 1M window by default.
                ("claude-opus-5", 1_000_000),
                ("claude-sonnet-5", 1_000_000),
                ("claude-haiku-5", 1_000_000),
                ("claude-fable", 1_000_000),
                ("claude-mythos", 1_000_000),
                ("opus", 200_000),
                ("sonnet", 200_000),
                ("haiku", 200_000),
                ("gpt-5", 272_000),
                ("gemini-3", 1_000_000),
            ]
            .into_iter()
            .map(|(k, v)| (k.into(), v))
            .collect(),
        }
    }
}
impl Config {
    fn validate(&self) -> Result<()> {
        ensure!(
            self.context_percent.is_finite()
                && self.context_percent > 0.
                && self.context_percent <= 100.,
            "context-percent must be in (0, 100]"
        );
        ensure!(
            self.cost_per_turn.is_finite() && self.cost_per_turn > 0.,
            "cost-per-turn must be positive"
        );
        ensure!(
            self.large_context_tokens > 0 && self.windows.values().all(|v| *v > 0),
            "token limits must be positive"
        );
        ensure!(
            self.claude_cache_minutes > 0
                && self.codex_cache_minutes > 0
                && self.claude_cache_minutes <= 1440
                && self.codex_cache_minutes <= 1440,
            "cache minutes must be 1–1440"
        );
        Ok(())
    }

    fn window(&self, model: Option<&str>) -> Option<u64> {
        let model = model?;
        // Claude's 1M-context variant is spelled with a "[1m]" suffix.
        if model.to_ascii_lowercase().ends_with("[1m]") {
            return Some(1_000_000);
        }
        self.windows
            .iter()
            .filter(|(prefix, _)| model.starts_with(prefix.as_str()))
            .max_by_key(|(prefix, _)| prefix.len())
            .map(|(_, n)| *n)
    }

    fn cache_ms(&self, agent: AgentKind) -> Option<i64> {
        let min = match agent {
            AgentKind::Claude => self.claude_cache_minutes,
            AgentKind::Codex => self.codex_cache_minutes,
            _ => return None,
        };
        Some(min as i64 * 60_000)
    }
}

#[derive(Debug, Default)]
struct Entry {
    state: LongSession,
    held: VecDeque<QueuedPrompt>,
    /// Durable claim on the originals copied into the replacement's first message.
    prompt_batch: Option<String>,
    /// The old session must not have received another message since the note.
    handoff_seq: Option<u64>,
    auto_attempted: bool,
    lead_fresh_queued: bool,
    /// The latest completed turn crossed the context-percent threshold. Cost
    /// alone may warn, but never triggers an automatic fresh start.
    auto_ok: bool,
    warning_spoke: Option<i64>,
    resume_spoke: Option<i64>,
    /// What the current plain warning is made of, so a dismissal can record it.
    warned_pct: Option<f64>,
    warned_cost: bool,
    /// The model-window mismatch was logged for this session.
    window_logged: bool,
    /// Restore an interrupted cache wait by resuming, rather than replaying a
    /// fresh launch whose outcome may be unknown.
    restored: bool,
}
/// Persisted as `long_dismissed.<id>`: what the owner dismissed for a session.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
struct Dismissed {
    /// Context warnings resume above this percent of the window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    above_pct: Option<f64>,
    /// A cost warning was dismissed; cost stays quiet for the session.
    #[serde(default)]
    cost: bool,
}

/// Outside the `auto_fresh.<session>` namespace, so no session id or cleanup can reach it.
pub(crate) const AUTO_FRESH_DEFAULT_KEY: &str = "auto_fresh_default";

#[derive(Default, Clone, Serialize, Deserialize)]
pub(super) struct AutoFresh {
    pub enabled: bool,
    #[serde(default)]
    pub state_folder: Option<std::path::PathBuf>,
}

#[derive(Clone, Serialize, Deserialize)]
struct PendingReplacement {
    replacement: SessionId,
    handoff_seq: u64,
    automatic: bool,
    #[serde(default)]
    ready: bool,
    #[serde(default)]
    moved_prompt_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    prompt_batch: Option<String>,
}

#[derive(Default)]
pub(super) struct LongSessions {
    entries: Mutex<HashMap<SessionId, Entry>>,
    config: Mutex<()>,
}

struct Preparing<'a> {
    daemon: &'a Daemon,
    id: &'a SessionId,
}
impl Drop for Preparing<'_> {
    fn drop(&mut self) {
        let mut entries = self.daemon.entries();
        let Some(e) = entries.get_mut(self.id).filter(|e| e.state.preparing) else {
            return;
        };
        e.state.preparing = false;
        let batch = e.prompt_batch.take();
        if batch.is_some() {
            e.state.cache = None;
        }
        e.state.error = Some("Handoff collection was interrupted.".into());
        drop(entries);
        self.daemon
            .review_replacement_prompts(self.id, batch.as_deref());
        self.daemon.notify_session_changed(self.id);
    }
}

impl Daemon {
    /// The owner's default for sessions created from now on (`auto_fresh_default`).
    pub(crate) fn auto_fresh_default(&self) -> bool {
        self.lock()
            .store
            .meta(AUTO_FRESH_DEFAULT_KEY)
            .ok()
            .flatten()
            .is_some_and(|v| v == "true")
    }

    pub(crate) fn set_auto_fresh_default(&self, enabled: bool) -> Result<()> {
        // Only sessions created from now on take it (see `Store::upsert_session`).
        self.lock()
            .store
            .set_meta(AUTO_FRESH_DEFAULT_KEY, if enabled { "true" } else { "false" })
    }

    /// The context percent where a long session warns and (when allowed) hands off.
    pub(crate) fn long_context_percent(&self) -> f64 {
        self.long_config().map_or(Config::default().context_percent, |c| c.context_percent)
    }

    pub(super) fn auto_fresh_setting(&self, id: &SessionId) -> AutoFresh {
        self.lock()
            .store
            .meta(&format!("auto_fresh.{id}"))
            .ok()
            .flatten()
            .and_then(|v| serde_json::from_str(&v).ok())
            .unwrap_or_default()
    }

    pub(crate) fn set_auto_fresh(
        &self,
        id: &SessionId,
        enabled: bool,
        state_folder: Option<std::path::PathBuf>,
    ) -> Result<()> {
        let _gate = self.prompt_gate.lock().unwrap_or_else(|p| p.into_inner());
        let s = self
            .summary(id)?
            .filter(|s| s.shared && s.status != SessionStatus::Done)
            .context("unknown or ended session")?;
        ensure!(
            enabled || state_folder.is_none(),
            "state folder requires auto fresh on"
        );
        let state_folder = match state_folder {
            Some(path) => {
                let path = if path.is_absolute() {
                    path
                } else {
                    s.cwd.context("session has no folder")?.join(path)
                };
                ensure!(
                    !path.as_os_str().is_empty()
                        && !path.to_string_lossy().chars().any(char::is_control),
                    "invalid state folder"
                );
                Some(path)
            }
            None if enabled => s.fresh_state_folder,
            None => None,
        };
        let setting = AutoFresh {
            enabled,
            state_folder,
        };
        self.lock().store.set_meta(
            &format!("auto_fresh.{id}"),
            &serde_json::to_string(&setting)?,
        )?;
        if let Some(e) = self.entries().get_mut(id) {
            if !enabled && self.started_by_agent(id).is_none() {
                e.auto_attempted = false;
                if e.state.replacement.is_some() {
                    self.save_pending(id, e)?;
                }
            }
            if enabled && e.state.replacement.is_none() && !e.state.preparing {
                e.auto_attempted = false;
            }
        }
        self.notify_session_changed(id);
        Ok(())
    }

    fn can_auto_fresh(&self, id: &SessionId) -> bool {
        self.started_by_agent(id).is_some() || self.auto_fresh_setting(id).enabled
    }

    fn long_config(&self) -> Result<Config> {
        let Some(dir) = self.data_dir() else {
            return Ok(Config::default());
        };
        let path = dir.join(CONFIG_FILE);
        let mut cfg = match std::fs::read_to_string(&path) {
            Ok(text) => toml::from_str::<Config>(&text)?,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Config::default(),
            Err(err) => return Err(err.into()),
        };
        let mut windows = Config::default().windows;
        windows.append(&mut cfg.windows);
        cfg.windows = windows;
        cfg.validate()?;
        Ok(cfg)
    }

    pub(crate) fn long_session_config(&self, set: Option<(String, String)>) -> Result<String> {
        let _lock = self
            .long_sessions
            .config
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let mut cfg = self.long_config()?;
        let changed = set.is_some();
        if let Some((key, value)) = set {
            match key.as_str() {
                "context-percent" => cfg.context_percent = value.parse()?,
                "cost-per-turn" => cfg.cost_per_turn = value.parse()?,
                "large-context-tokens" => cfg.large_context_tokens = value.parse()?,
                "claude-cache-minutes" => cfg.claude_cache_minutes = value.parse()?,
                "codex-cache-minutes" => cfg.codex_cache_minutes = value.parse()?,
                key if key.starts_with("window:") && key.len() > 7 => {
                    cfg.windows.insert(key[7..].to_owned(), value.parse()?);
                }
                _ => bail!("unknown long-session setting {key}"),
            }
        }
        cfg.validate()?;
        let text = toml::to_string_pretty(&cfg)?;
        if let Some(dir) = self.data_dir() {
            let path = dir.join(CONFIG_FILE);
            if !path.exists() || changed {
                let tmp = dir.join(format!("{CONFIG_FILE}.tmp"));
                std::fs::write(&tmp, &text)?;
                std::fs::rename(tmp, path)?;
            }
        }
        Ok(text)
    }

    fn entries(&self) -> std::sync::MutexGuard<'_, HashMap<SessionId, Entry>> {
        self.long_sessions
            .entries
            .lock()
            .unwrap_or_else(|p| p.into_inner())
    }

    pub(super) fn long_session_state(&self, s: &SessionSummary) -> Option<LongSession> {
        if !s.shared || s.status == SessionStatus::Done {
            return None;
        }
        let entries = self.entries();
        let entry = entries.get(&s.id)?;
        let mut state = entry.state.clone();
        // Never offer a fresh start while a turn is running.
        if s.status != SessionStatus::Waiting || entry.warning_spoke != s.spoke_ms {
            state.warning = None;
        }
        (state != LongSession::default()).then_some(state)
    }

    pub(super) fn handoff_can_collect(&self, id: &SessionId) -> bool {
        self.entries()
            .get(id)
            .is_none_or(|e| e.state.preparing || (e.held.is_empty() && !e.restored))
    }

    pub(super) fn long_session_busy(&self, id: &SessionId) -> bool {
        self.entries()
            .get(id)
            .is_some_and(|e| e.state.preparing || e.state.cache.is_some() || e.restored)
    }

    pub(super) fn clear_long_session(&self, id: &SessionId) {
        let entry = self.entries().remove(id);
        if let Some(entry) = entry {
            if let Some(batch) = entry.prompt_batch.as_deref() {
                if entry.state.replacement_ready {
                    if let Err(error) = self.lock().store.finish_prompt_dispatch(id, batch) {
                        tracing::warn!(%id, %error, "could not retire replacement prompts");
                    }
                } else {
                    self.review_replacement_prompts(id, Some(batch));
                }
            }
            let mut g = self.lock();
            let _ = g.store.clear_cache_prompts(id);
            let _ = g.store.delete_meta(&format!("fresh_pending.{id}"));
            let _ = g.store.delete_meta(&format!("cache_offer.{id}"));
        }
    }

    pub(super) fn restore_fresh_replacements(&self) -> Result<()> {
        let pending = {
            let g = self.lock();
            g.store
                .sessions()?
                .into_iter()
                .filter(|s| s.shared)
                .filter_map(|s| {
                    let json = g
                        .store
                        .meta(&format!("fresh_pending.{}", s.id))
                        .ok()
                        .flatten()?;
                    let pending: PendingReplacement = serde_json::from_str(&json).ok()?;
                    Some((s.id, pending))
                })
                .collect::<Vec<_>>()
        };
        let mut entries = self.entries();
        for (id, p) in pending {
            let e = entries.entry(id.clone()).or_default();
            e.prompt_batch = p.prompt_batch;
            // Older pending replacements kept their original copies in cache.
            let adopted = e.prompt_batch.is_none() && !e.held.is_empty();
            if adopted {
                self.claim_replacement_prompts(&id, e)?;
            }
            e.restored = false;
            e.state.cache = None;
            e.handoff_seq = Some(p.handoff_seq);
            e.auto_attempted = p.automatic;
            e.state.replacement = Some(p.replacement);
            e.state.replacement_ready = p.ready;
            e.state.moved_prompt_ids = p.moved_prompt_ids;
            if adopted {
                self.save_pending(&id, e)?;
            }
        }
        let claims = self.lock().store.replacement_prompt_claims()?;
        for (id, batch) in claims {
            if entries.get(&id).and_then(|e| e.prompt_batch.as_deref()) != Some(batch.as_str()) {
                self.lock().store.review_replacement_prompts(&id, &batch)?;
            }
        }
        Ok(())
    }

    fn save_pending(&self, id: &SessionId, e: &Entry) -> Result<()> {
        let pending = PendingReplacement {
            replacement: e.state.replacement.clone().context("missing replacement")?,
            handoff_seq: e.handoff_seq.context("missing handoff")?,
            automatic: e.auto_attempted,
            ready: e.state.replacement_ready,
            moved_prompt_ids: e.state.moved_prompt_ids.clone(),
            prompt_batch: e.prompt_batch.clone(),
        };
        self.lock().store.set_meta(
            &format!("fresh_pending.{id}"),
            &serde_json::to_string(&pending)?,
        )
    }

    pub(super) fn restore_cache_prompt(&self, id: &SessionId, p: QueuedPrompt) -> usize {
        let mut entries = self.entries();
        let e = entries.entry(id.clone()).or_default();
        e.held.push_back(p);
        if e.state.cache.is_none() && e.state.replacement.is_none() {
            e.state.cache = self
                .lock()
                .store
                .meta(&format!("cache_offer.{id}"))
                .ok()
                .flatten()
                .and_then(|v| serde_json::from_str(&v).ok());
        }
        e.restored = e.state.cache.is_none() && e.state.replacement.is_none();
        e.held.len()
    }

    /// Claim every original row before handing any copy to the launcher.
    fn claim_replacement_prompts(
        &self,
        id: &SessionId,
        e: &mut Entry,
    ) -> Result<Option<QueuedPrompt>> {
        {
            let g = self.lock();
            e.held.retain(|p| g.store.goal_still_waiting(id, p));
        }
        if e.held.is_empty() {
            return Ok(None);
        }
        let batch = self
            .lock()
            .store
            .mark_prompt_batch(id, "replacement", e.held.make_contiguous())?
            .context("replacement prompts have no durable claim")?;
        e.prompt_batch = Some(batch);
        Ok(Some(QueuedPrompt::combine(e.held.drain(..).collect())))
    }

    fn review_replacement_prompts(&self, id: &SessionId, batch: Option<&str>) {
        if let Some(batch) = batch {
            if let Err(error) = self.lock().store.review_replacement_prompts(id, batch) {
                tracing::warn!(%id, %error, "could not flag replacement prompts for review");
            }
            let _ = self
                .bus
                .send(super::BusMsg::PromptReviewsChanged(id.clone()));
        }
    }

    pub(super) fn remove_recalled_cache_prompt(&self, id: &SessionId, prompt_id: &str) {
        let mut entries = self.entries();
        let Some(e) = entries.get_mut(id) else { return };
        let before = e.held.len();
        e.held.retain(|p| p.id.as_deref() != Some(prompt_id));
        if before == e.held.len() || !e.held.is_empty() {
            return;
        }
        e.state.cache = None;
        e.restored = false;
        drop(entries);
        if let Err(error) = self.lock().store.delete_meta(&format!("cache_offer.{id}")) {
            tracing::warn!(%id, %error, "could not clear recalled prompt's cache offer");
        }
        self.notify_session_changed(id);
    }

    /// Use the accounting's latest measured turn, not session lifetime totals.
    fn measurement(
        &self,
        s: &SessionSummary,
    ) -> Result<Option<(Option<String>, u64, Option<f64>)>> {
        let (context, totals) = self.lock().store.latest_turn_usage(&s.id)?;
        let Some((model, n)) = context else {
            return Ok(None);
        };
        let model = model.or_else(|| s.model.clone());
        let prices = self.token_prices();
        let priced = totals
            .into_iter()
            .map(|(m, t)| (m.or_else(|| model.clone()), t))
            .collect();
        let cost = super::tokens::breakdown(&prices, priced)
            .0
            .and_then(|u| u.estimated_usd);
        Ok(Some((model, n, cost)))
    }

    pub(super) fn assess_long_session(&self, id: &SessionId) {
        if let Err(err) = self.assess_long_session_inner(id) {
            tracing::debug!(%id, %err, "assessing long session");
        }
    }

    fn assess_long_session_inner(&self, id: &SessionId) -> Result<()> {
        {
            let g = self.lock();
            if !g.store.session(id)?.is_some_and(|s| s.shared)
                || !g
                    .trackers
                    .get(id)
                    .is_some_and(|t| t.status() == SessionStatus::Waiting)
            {
                return Ok(());
            }
        }
        let Some(s) = self.summary(id)? else {
            return Ok(());
        };
        if !s.shared || s.status != SessionStatus::Waiting || !s.accepts_prompts {
            return Ok(());
        }
        if !self.lock().store.last_turn_is_finished(id)? {
            return Ok(());
        }
        let Some((model, n, cost)) = self.measurement(&s)? else {
            return Ok(());
        };
        let cfg = self.long_config()?;
        let mut dismissed = self.dismissed(id);
        let mut reasons = vec![];
        let mut context_hit = false;
        let mut context_unknown = false;
        let mut warned_pct = None;
        if let Some(window) = cfg.window(model.as_deref()) {
            let pct = 100. * n as f64 / window as f64;
            if pct > 100. {
                // More tokens than the window: the table is wrong for this
                // model. Say nothing about context and never auto-fresh on it.
                context_unknown = true;
                let first = !std::mem::replace(
                    &mut self.entries().entry(id.clone()).or_default().window_logged,
                    true,
                );
                if first {
                    tracing::warn!(
                        %id, model = model.as_deref().unwrap_or(""), tokens = n, window,
                        "measured context exceeds the configured model window; \
                         ignoring context for this session"
                    );
                }
            } else {
                if pct <= cfg.context_percent && dismissed.above_pct.take().is_some() {
                    // Back under the base threshold (fresh start, compaction):
                    // a later climb warns from the base level again.
                    self.save_dismissed(id, &dismissed)?;
                }
                let level = dismissed
                    .above_pct
                    .map_or(cfg.context_percent, |d| d.max(cfg.context_percent));
                if pct > level {
                    context_hit = true;
                    warned_pct = Some(pct);
                    reasons.push(format!(
                        "context is {pct:.0}% of the model window ({n} tokens)"
                    ));
                }
            }
        }
        let mut cost_hit = false;
        if let Some(cost) = cost
            && cost > cfg.cost_per_turn
            && !dismissed.cost
        {
            cost_hit = true;
            reasons.push(format!("last turn estimated at ${cost:.2}"));
        }
        if reasons.is_empty() && context_unknown {
            // This turn says nothing either way: keep the current warning (and
            // its sent notice) rather than clearing it, or the next turn back
            // under the window would count as a new crossing and notify again.
            return Ok(());
        }
        let warning = (!reasons.is_empty()).then(|| {
            format!(
                "Long session: {}. Start fresh with a handoff note.",
                reasons.join("; ")
            )
        });
        if !self.summary(id)?.is_some_and(|current| {
            current.status == SessionStatus::Waiting && current.spoke_ms == s.spoke_ms
        }) {
            return Ok(());
        }
        let (changed, crossing) = {
            let mut entries = self.entries();
            let e = entries.entry(id.clone()).or_default();
            if e.state.preparing || e.state.replacement.is_some() {
                return Ok(());
            }
            let changed = e.state.warning != warning || e.warning_spoke != s.spoke_ms;
            let crossing = e.state.warning.is_none() && warning.is_some();
            e.warning_spoke = s.spoke_ms;
            e.auto_ok = context_hit;
            e.warned_pct = warned_pct;
            e.warned_cost = cost_hit;
            if warning.is_none() {
                e.auto_attempted = false;
            }
            // Update the banner for the latest completed turn, but only emit a crossing notice once.
            if changed {
                e.state.warning = warning.clone();
            }
            (changed, crossing)
        };
        let key = format!("long_warning.{id}");
        let was_warned = self.lock().store.meta(&key)?.is_some();
        if warning.is_none() && was_warned {
            self.lock().store.delete_meta(&key)?;
        } else if crossing && !was_warned {
            self.lock().store.set_meta(&key, "1")?;
            self.long_notice(&s, warning.unwrap());
        }
        if changed {
            self.notify_session_changed(id);
        }
        Ok(())
    }

    fn dismissed(&self, id: &SessionId) -> Dismissed {
        self.lock()
            .store
            .meta(&format!("long_dismissed.{id}"))
            .ok()
            .flatten()
            .and_then(|v| serde_json::from_str(&v).ok())
            .unwrap_or_default()
    }

    fn save_dismissed(&self, id: &SessionId, d: &Dismissed) -> Result<()> {
        let key = format!("long_dismissed.{id}");
        let mut g = self.lock();
        if *d == Dismissed::default() {
            g.store.delete_meta(&key)
        } else {
            g.store.set_meta(&key, &serde_json::to_string(d)?)
        }
    }

    /// The owner dismissed the plain long-session warning. Context warnings
    /// return 20 points of the window above where it was dismissed; a cost
    /// warning stays dismissed for the session. No warning showing: nothing to do.
    pub(crate) fn dismiss_long_session(&self, id: &SessionId) -> Result<()> {
        let s = self.summary(id)?.context("unknown session")?;
        let mut record = self.dismissed(id);
        {
            let mut entries = self.entries();
            let Some(e) = entries.get_mut(id) else {
                return Ok(());
            };
            if e.state.warning.is_none()
                || e.state.preparing
                || e.state.cache.is_some()
                || e.state.replacement.is_some()
            {
                return Ok(());
            }
            if let Some(pct) = e.warned_pct {
                record.above_pct = Some((pct + DISMISS_STEP_POINTS).min(DISMISS_MAX_PCT).max(pct));
            }
            record.cost |= e.warned_cost;
            self.save_dismissed(id, &record)?;
            e.state.warning = None;
            e.auto_ok = false;
            e.warned_pct = None;
            e.warned_cost = false;
            e.warning_spoke = s.spoke_ms;
        }
        // The crossing marker is cleared so a later warning announces itself.
        let _ = self.lock().store.delete_meta(&format!("long_warning.{id}"));
        self.notify_session_changed(id);
        Ok(())
    }

    fn long_notice(&self, s: &SessionSummary, text: String) {
        let _ = self.ingest(
            &SessionUpdate::for_native(NativeSessionRef::new(s.agent, s.native_id.clone())),
            EventSource::Daemon,
            vec![EventKind::Notice {
                level: Level::Warning,
                text,
            }],
        );
    }

    /// Called under prompt_gate, before the prompt can reach either delivery path.
    pub(super) fn send_user_prompt(
        &self,
        id: &SessionId,
        prompt: QueuedPrompt,
    ) -> Result<Delivery> {
        // A paused helper takes only its Lead's or the owner's message; that
        // resumes it, and a refused delivery puts the pause back.
        let before = self.circles_prompt(id, &prompt.device)?;
        let result = self.send_user_prompt_resumed(id, prompt);
        if result.is_err()
            && let Some(before) = before
        {
            self.circles_restore(id, before);
        }
        result
    }

    fn send_user_prompt_resumed(
        &self,
        id: &SessionId,
        mut prompt: QueuedPrompt,
    ) -> Result<Delivery> {
        let s = self
            .summary(id)?
            .filter(|s| s.shared)
            .context("unknown session")?;
        ensure!(s.status != SessionStatus::Done, "the session has ended");
        ensure!(
            s.accepts_prompts,
            "This session wasn't started through Styrman, so it can't take messages from the phone. Start it again in a new terminal tab after `styr setup`."
        );
        {
            let mut entries = self.entries();
            if let Some(e) = entries.get_mut(id) {
                ensure!(
                    !e.state.preparing,
                    "a handoff note is being collected; send the prompt after it finishes"
                );
                if e.state.cache.is_some() || e.restored {
                    Self::persist_prompt(&self.lock(), id, "cache", &mut prompt)?;
                    e.held.push_back(prompt);
                    return Ok(Delivery::Queued(e.held.len()));
                }
            }
        }
        if !self.terminals.has_pending_prompt(id)
            && self.prompts.queued(id) == 0
            && !self.has_active_prompt_offer(id)
            && let Some(offer) = self.cache_offer(&s)
        {
            self.hold_cache(id, offer, vec![prompt], None)?;
            return Ok(Delivery::Queued(1));
        }
        self.send_prompt_once(id, prompt)
    }

    fn cache_offer(&self, s: &SessionSummary) -> Option<CacheOffer> {
        // A cold handoff itself re-reads the same context at full price, then
        // writes a note and starts another context. For this delivery, resume is
        // cheaper for Styrman-started helpers. E independently replaces long
        // helpers when they have no tasks left.
        if !s.shared
            || !s.accepts_prompts
            || s.status != SessionStatus::Waiting
            || self.can_auto_fresh(&s.id)
            || self.entries().get(&s.id).is_some_and(|e| {
                e.state.preparing
                    || e.state.cache.is_some()
                    || e.restored
                    || e.state.replacement.is_some()
                    || (e.resume_spoke.is_some() && e.resume_spoke == s.spoke_ms)
            })
        {
            return None;
        }
        let config = self.long_config().ok()?;
        let lifetime = config.cache_ms(s.agent)?;
        if now_ms().saturating_sub(s.spoke_ms.unwrap_or(s.created_ms)) <= lifetime {
            return None;
        }
        let (model, n, _) = self.measurement(s).ok()??;
        if n <= config.large_context_tokens {
            return None;
        }
        let cost = super::tokens::cost(
            &self.token_prices(),
            model.as_deref(),
            Tokens {
                input: n,
                ..Default::default()
            },
        );
        Some(CacheOffer {
            id: crate::launcher::random_hex(),
            context_tokens: n,
            deadline_ms: now_ms() + CACHE_DECISION_MS,
            resume_usd: cost,
        })
    }

    fn hold_cache(
        &self,
        id: &SessionId,
        offer: CacheOffer,
        mut prompts: Vec<QueuedPrompt>,
        source: Option<&str>,
    ) -> Result<()> {
        let mut entries = self.entries();
        let e = entries.entry(id.clone()).or_default();
        ensure!(e.held.is_empty(), "cache decision is already pending");
        {
            let mut g = self.lock();
            if source.is_none() {
                Self::validate_prompt_lifecycle(&g, id, &prompts[0])?;
            }
            g.store
                .set_meta(
                    &format!("cache_offer.{id}"),
                    &serde_json::to_string(&offer)?,
                )
                .context(crate::prompts::SAVE_ERROR)?;
            if let Some(source) = source {
                g.store
                    .move_prompt_queue(id, source, "cache", Some(&prompts))?;
            } else {
                Self::persist_prompt(&g, id, "cache", &mut prompts[0])?;
            }
        }
        e.held.extend(prompts);
        e.state.cache = Some(offer);
        e.state.error = None;
        drop(entries);
        self.notify_session_changed(id);
        Ok(())
    }

    /// Prompts can also have been queued while a wrapper was away. Check again
    /// at attach/StopWait before they are taken. Internal handoffs and pipeline
    /// tasks are not intercepted (their own state machines own delivery).
    pub(crate) fn hold_queued_cache(&self, id: &SessionId, terminal: bool) {
        let _gate = self.prompt_gate.lock().unwrap_or_else(|p| p.into_inner());
        self.hold_queued_cache_locked(id, terminal);
    }

    pub(crate) fn hold_queued_cache_locked(&self, id: &SessionId, terminal: bool) {
        // Copy/persist/clear as one delivery operation. The other queue locks
        // are never held across the store write (the pipeline takes store then queue).
        let _delivery = if terminal {
            &self.terminals.delivery_gate
        } else {
            &self.prompts.delivery_gate
        }
        .lock()
        .unwrap_or_else(|p| p.into_inner());
        if (terminal && self.terminals.has_typed_prompt(id)) || self.has_active_prompt_offer(id) {
            return;
        }
        let Some(s) = self.summary(id).ok().flatten() else {
            return;
        };
        let Some(offer) = self.cache_offer(&s) else {
            return;
        };
        let mut queued = if terminal {
            self.terminals.queued(id)
        } else {
            self.prompts.snapshot(id)
        };
        // A newer goal may have removed an older copy from the durable queue.
        // Only offer to move prompts that can still be dispatched.
        {
            let g = self.lock();
            queued.retain(|prompt| g.store.goal_still_waiting(id, prompt));
        }
        if queued.is_empty()
            || queued.iter().any(|p| {
                notes::is_handoff_prompt(&p.text) || p.device.as_str() == super::pipeline::DEVICE
            })
        {
            return;
        }
        let source = if terminal { "terminal" } else { "hook" };
        if self.hold_cache(id, offer, queued, Some(source)).is_ok() {
            if terminal {
                self.terminals.clear_queue(id);
            } else {
                self.prompts.clear_queued(id);
            }
        }
    }

    /// Release all held prompts together to the original session.
    fn resume_cache_locked(&self, id: &SessionId) -> Result<()> {
        let s = self
            .summary(id)?
            .filter(|s| s.shared && s.status != SessionStatus::Done)
            .context("session ended")?;
        let mut entries = self.entries();
        let e = entries.get_mut(id).context("no cache offer")?;
        let terminal = self.terminals.launch_of(id).is_some();
        let destination = if terminal { "terminal" } else { "hook" };
        {
            let mut g = self.lock();
            g.store.delete_meta(&format!("cache_offer.{id}"))?;
            g.store.move_prompt_queue(id, "cache", destination, None)?;
        }
        let prompts = e.held.drain(..).collect::<Vec<_>>();
        e.state.cache = None;
        e.restored = false;
        e.resume_spoke = s.spoke_ms;
        drop(entries);
        // A wrapper can disappear while the choice is on screen. Preserve its
        // queue for reattach (a Claude StopWait can also drain it as fallback).
        if terminal {
            for p in prompts {
                self.terminals.enqueue(id, p);
            }
            self.pump_terminal(id);
        } else {
            self.prompts.submit_many(id, prompts);
        }
        self.notify_session_changed(id);
        Ok(())
    }

    pub(crate) async fn decide_cache(
        self: &Arc<Self>,
        id: &SessionId,
        offer: &str,
        fresh: bool,
    ) -> Result<()> {
        if fresh {
            self.fresh_with(id, Some(offer), false, crate::launcher::open_terminal)
                .await?;
        } else {
            let _gate = self.prompt_gate.lock().unwrap_or_else(|p| p.into_inner());
            ensure!(
                self.entries()
                    .get(id)
                    .is_some_and(|e| !e.state.preparing
                        && e.state.cache.as_ref().is_some_and(|c| c.id == offer)),
                "cache offer has expired or was answered"
            );
            self.resume_cache_locked(id)?;
        }
        Ok(())
    }

    /// A prompt to this session would wait behind a context choice or a note collection.
    pub(super) fn lead_prompt_would_be_held(&self, id: &SessionId) -> bool {
        self.entries()
            .get(id)
            .is_some_and(|e| e.state.preparing || e.state.cache.is_some() || e.restored)
    }

    pub(super) fn queue_lead_fresh(self: &Arc<Self>, id: SessionId) -> Result<()> {
        {
            let mut entries = self.entries();
            let entry = entries.entry(id.clone()).or_default();
            ensure!(
                !entry.lead_fresh_queued
                    && !entry.state.preparing
                    && entry.state.replacement.is_none(),
                "a fresh start is already in progress or awaiting confirmation"
            );
            entry.lead_fresh_queued = true;
        }

        // The command runs during an agent turn. Return before asking that
        // same agent for the handoff, which requires an idle session.
        let daemon = self.clone();
        tokio::spawn(async move {
            if let Err(err) = daemon.run_queued_lead_fresh(&id).await {
                tracing::warn!(%id, %err, "Lead restart did not complete");
                let error = format!("Fresh restart did not complete: {err:#}");
                if let Some(entry) = daemon.entries().get_mut(&id) {
                    entry.lead_fresh_queued = false;
                    entry.state.error = Some(error.clone());
                }
                daemon.notify_session_changed(&id);
                if let Ok(Some(lead)) = daemon.summary(&id)
                    && lead.shared
                {
                    daemon.long_notice(&lead, error);
                    if let Err(error) = daemon.send_prompt(
                        &id,
                        "Styrman: Your queued fresh restart failed. See the session timeline for details.",
                        "daemon".into(),
                        None,
                    ) {
                        tracing::warn!(%id, %error, "could not tell the Lead its fresh restart failed");
                    }
                }
            }
        });
        Ok(())
    }

    async fn run_queued_lead_fresh(self: &Arc<Self>, id: &SessionId) -> Result<()> {
        let mut bus = self.subscribe();
        let idle = tokio::time::timeout(Duration::from_secs(120), async {
            loop {
                if self.queued_lead_is_idle(id)? {
                    return Ok::<_, anyhow::Error>(());
                }
                receive_fresh_update(&mut bus, &[id]).await?;
            }
        })
        .await;
        match idle {
            Ok(result) => result?,
            Err(_) => {
                // Keep the request armed for one more attempt. Subscribe
                // before checking idle to catch a turn ending at the deadline.
                bus = bus.resubscribe();
                loop {
                    if self.queued_lead_is_idle(id)?
                        && self.lock().store.last_turn_is_finished(id)?
                    {
                        break;
                    }
                    if receive_fresh_update(&mut bus, &[id]).await? {
                        break;
                    }
                }
            }
        }

        let replacement = self.fresh_session(id).await?;
        tokio::time::timeout(Duration::from_secs(120), async {
            loop {
                let old = self.summary(id)?.context("original session vanished")?;
                if !old.shared || old.status == SessionStatus::Done {
                    return Ok(());
                }
                let new = self
                    .summary(&replacement)?
                    .context("replacement vanished")?;
                ensure!(
                    new.shared && new.status != SessionStatus::Done,
                    "replacement closed"
                );
                if self.replacement_ready(id, &replacement)? {
                    return self.confirm_fresh(id, &replacement);
                }
                receive_fresh_update(&mut bus, &[id, &replacement]).await?;
            }
        })
        .await
        .context("waiting for the replacement to take its first message")?
    }

    /// Called from the ingest path after a batch with a turn end that was not
    /// an interrupt, once the daemon lock is released.
    pub(super) fn daily_restart_turn_ended(&self, id: &SessionId) {
        if let Err(err) = self.daily_restart_at(id, now_ms()) {
            tracing::debug!(%id, %err, "daily Lead restart check");
        }
    }

    /// Sends the daily restart prompt to `id` when it is a shared, idle Lead
    /// that has run for a day (or since its last same-terminal conversation),
    /// has no owner prompt waiting, no live goal work, and was not sent the
    /// prompt within the last day. The Lead then restarts itself with its own
    /// `styr fresh`; nothing here forces a fresh start. Returns whether the
    /// prompt was sent.
    fn daily_restart_at(&self, id: &SessionId, now: i64) -> Result<bool> {
        // Cheap gates first: one row read and one point meta, no summary.
        let (role, shared, started) = {
            let g = self.lock();
            let Some(rec) = g.store.session(id)? else {
                return Ok(false);
            };
            let since = g
                .store
                .meta(&format!("{DAILY_SINCE_KEY}{id}"))?
                .and_then(|v| v.parse::<i64>().ok())
                .unwrap_or(i64::MIN);
            (rec.role, rec.shared, rec.created_ms.max(since))
        };
        if role != Some(styr_core::ipc::SessionRole::Lead)
            || !shared
            || now.saturating_sub(started) < DAILY_RESTART_MS
        {
            return Ok(false);
        }
        let idle = self
            .lock()
            .trackers
            .get(id)
            .is_some_and(|t| t.status() == SessionStatus::Waiting);
        if !idle || self.daily_restart_cooling(id, now)? {
            return Ok(false);
        }
        let busy = self.entries().get(id).is_some_and(|e| {
            e.state.preparing
                || e.state.replacement.is_some()
                || e.lead_fresh_queued
                || e.state.cache.is_some()
                || e.restored
        });
        if busy || self.has_pending_prompt_work(id) {
            return Ok(false);
        }
        let Some(s) = self.summary(id)?.filter(|s| s.accepts_prompts) else {
            return Ok(false);
        };
        if self.lead_goal_work_active(&s.id)? {
            return Ok(false);
        }
        let Some(marker) = self.claim_daily_restart(id, now)? else {
            return Ok(false);
        };
        self.deliver_daily_restart(id, &marker)
    }

    /// Whether `id`'s last reminder is still inside its day.
    fn daily_restart_cooling(&self, id: &SessionId, now: i64) -> Result<bool> {
        let last = self.lock().store.meta(&format!("{DAILY_RESTART_KEY}{id}"))?;
        Ok(last
            .as_deref()
            .and_then(marker_time)
            .is_some_and(|last| now.saturating_sub(last) < DAILY_RESTART_MS))
    }

    /// Reads and writes the cooldown marker under one daemon lock. Returns the
    /// marker this call wrote, or `None` when a reminder is still cooling.
    fn claim_daily_restart(&self, id: &SessionId, now: i64) -> Result<Option<String>> {
        let key = format!("{DAILY_RESTART_KEY}{id}");
        let mut g = self.lock();
        let cooling = g
            .store
            .meta(&key)?
            .as_deref()
            .and_then(marker_time)
            .is_some_and(|last| now.saturating_sub(last) < DAILY_RESTART_MS);
        if cooling {
            return Ok(None);
        }
        let marker = format!("{now}-{}", crate::launcher::random_hex());
        g.store.set_meta(&key, &marker)?;
        Ok(Some(marker))
    }

    /// Clears the marker only if it is still the one this attempt wrote, so a
    /// failed send never erases a newer reminder's cooldown.
    fn release_daily_restart(&self, id: &SessionId, marker: &str) {
        let key = format!("{DAILY_RESTART_KEY}{id}");
        let mut g = self.lock();
        if g.store.meta(&key).ok().flatten().as_deref() == Some(marker) {
            let _ = g.store.delete_meta(&key);
        }
    }

    /// Sends the reminder under `prompt_gate`, after checking again that no
    /// owner prompt is waiting anywhere. Owner prompts take the same gate, so
    /// one that arrives later queues behind the reminder instead of competing
    /// with it. A reminder that loses the check releases its marker.
    fn deliver_daily_restart(&self, id: &SessionId, marker: &str) -> Result<bool> {
        let _gate = self.prompt_gate.lock().unwrap_or_else(|p| p.into_inner());
        if self.has_pending_prompt_work(id) {
            self.release_daily_restart(id, marker);
            return Ok(false);
        }
        let prompt = QueuedPrompt::new(DAILY_RESTART_PROMPT, "daemon".into(), None);
        match self.send_user_prompt(id, prompt) {
            Ok(_) => Ok(true),
            Err(err) => {
                self.release_daily_restart(id, marker);
                Err(err)
            }
        }
    }

    /// Whether this Lead still coordinates live work: a member or descendant
    /// of its goal is Working or NeedsApproval, or a launch for one is waiting
    /// in the usage queue.
    fn lead_goal_work_active(&self, lead: &SessionId) -> Result<bool> {
        let sessions = self.summary_list(false, false, false)?.0;
        let parents = Self::goal_parents(&sessions);
        let mut members = {
            let g = self.lock();
            let mut members = g.store.goal_added_members(lead)?;
            members.extend(g.store.goal_prior_leads(lead)?);
            members
        };
        members.insert(lead.clone());
        {
            let g = self.lock();
            for s in &sessions {
                let busy = g.trackers.get(&s.id).is_some_and(|t| {
                    matches!(
                        t.status(),
                        SessionStatus::Working | SessionStatus::NeedsApproval
                    )
                });
                if busy
                    && Self::goal_ancestry(&s.id, &parents)
                        .iter()
                        .any(|id| members.contains(*id))
                {
                    return Ok(true);
                }
            }
        }
        self.goal_launch_pending(lead, &members)
    }

    fn queued_lead_is_idle(&self, id: &SessionId) -> Result<bool> {
        let old = self.summary(id)?.context("original session vanished")?;
        ensure!(
            old.shared && old.status != SessionStatus::Done,
            "original session closed"
        );
        Ok(old.status == SessionStatus::Waiting)
    }

    pub(crate) async fn fresh_session(self: &Arc<Self>, id: &SessionId) -> Result<SessionId> {
        let open: crate::launcher::TerminalOpener = crate::launcher::open_terminal;
        #[cfg(feature = "testkit")]
        let open = self.lead_test_terminal.get().copied().unwrap_or(open);
        self.fresh_with(id, None, false, open).await
    }

    /// Shared by the explicit CLI/app action and the idle-helper manager. The
    /// opener is injectable so tests never launch an agent or terminal.
    async fn fresh_with<F>(
        self: &Arc<Self>,
        id: &SessionId,
        offer: Option<&str>,
        automatic: bool,
        open: F,
    ) -> Result<SessionId>
    where
        F: FnOnce(&str, &Path, &str, &str, Option<&str>) -> Result<&'static str> + Send + 'static,
    {
        let old = {
            let _gate = self.prompt_gate.lock().unwrap_or_else(|p| p.into_inner());
            let s = self.summary(id)?.context("unknown session")?;
            ensure!(
                s.shared && s.accepts_prompts && s.status == SessionStatus::Waiting,
                "session must be shared and idle"
            );
            ensure!(
                !self.has_pending_prompt_work(id),
                "session has queued prompts"
            );
            ensure!(
                !self.peer_is_busy(id) && self.lock().store.assigned_task(id)?.is_none(),
                "session has a task or peer reply in progress"
            );
            if automatic {
                ensure!(
                    self.can_auto_fresh(id)
                        && s.in_terminal_wrapper
                        && !self.lead_has_queued_task(&s)?,
                    "session has work queued or is not eligible for automatic fresh"
                );
            }
            let mut entries = self.entries();
            let e = entries.entry(id.clone()).or_default();
            ensure!(
                !e.state.preparing && e.state.replacement.is_none(),
                "a fresh start is already in progress or awaiting confirmation"
            );
            if let Some(offer) = offer {
                ensure!(
                    e.state
                        .cache
                        .as_ref()
                        .is_some_and(|c| c.id == offer && c.deadline_ms > now_ms()),
                    "cache offer expired or was answered"
                );
            } else if automatic {
                ensure!(
                    e.state.cache.is_none() && e.held.is_empty(),
                    "cache decision is pending"
                );
                ensure!(e.auto_ok, "context is below the automatic fresh threshold");
            }
            e.state.preparing = true;
            e.state.error = None;
            if automatic {
                e.auto_attempted = true;
            }
            s
        };
        let _preparing = Preparing { daemon: self, id };
        self.notify_session_changed(id);
        let result = self.prepare_replacement(&old, open).await;
        let err = match result {
            Ok((replacement, seq)) => {
                let gate = self.prompt_gate.lock().unwrap_or_else(|p| p.into_inner());
                let mut entries = self.entries();
                let e = entries.entry(id.clone()).or_default();
                e.state.preparing = false;
                e.state.cache = None;
                e.state.warning = None;
                e.state.replacement = Some(replacement.clone());
                e.handoff_seq = Some(seq);
                // Never auto-end a user session, even if it has been asked by another agent.
                e.auto_attempted = automatic && self.can_auto_fresh(id);
                match self.save_pending(id, e) {
                    Ok(()) => {
                        drop(entries);
                        self.notify_session_changed(id);
                        return Ok(replacement);
                    }
                    Err(err) if old.role == Some(styr_core::ipc::SessionRole::Lead) => {
                        e.state.preparing = true;
                        e.state.replacement = None;
                        e.handoff_seq = None;
                        drop(entries);
                        drop(gate);
                        self.rollback_fresh_launch(id, &replacement, old.agent);
                        err
                    }
                    Err(err) => return Err(err),
                }
            }
            Err(err) => err,
        };
        let _gate = self.prompt_gate.lock().unwrap_or_else(|p| p.into_inner());
        let (has_held, batch) = {
            let mut entries = self.entries();
            let e = entries.entry(id.clone()).or_default();
            e.state.preparing = false;
            let batch = e.prompt_batch.take();
            if batch.is_some() {
                e.state.cache = None;
            }
            e.state.error = Some(format!("Fresh start failed: {err:#}"));
            (!e.held.is_empty(), batch)
        };
        self.review_replacement_prompts(id, batch.as_deref());
        if has_held {
            self.resume_cache_locked(id)?;
        }
        self.notify_session_changed(id);
        Err(err)
    }

    fn rollback_fresh_launch(&self, old: &SessionId, new: &SessionId, agent: AgentKind) {
        let parent = self.started_by_agent(old);
        let _ = self
            .lock()
            .store
            .delete_meta(&format!("fresh_successor.{old}"));
        let _ = self.lock().store.delete_meta(&format!("auto_fresh.{new}"));
        let _ = self.move_fresh_crew(new, old, agent, parent.as_ref());
        if self.end_session(new).is_err()
            && let Some(n) = self.summary(new).ok().flatten()
        {
            let _ = self.set_sharing(&NativeSessionRef::new(n.agent, n.native_id), false);
        }
    }

    async fn prepare_replacement<F>(
        self: &Arc<Self>,
        old: &SessionSummary,
        open: F,
    ) -> Result<(SessionId, u64)>
    where
        F: FnOnce(&str, &Path, &str, &str, Option<&str>) -> Result<&'static str> + Send + 'static,
    {
        let cwd = old.cwd.clone().context("session has no folder")?;
        let role = old.role;
        let is_lead = role == Some(styr_core::ipc::SessionRole::Lead);
        let state_folder = old.fresh_state_folder.as_deref().filter(|_| !is_lead);
        let ask = notes::handoff_ask(state_folder);
        let playbook_chars = if is_lead {
            self.lead_prompt(old.name.as_deref(), None)?.chars().count()
        } else {
            0
        };
        let note = self.request_fresh_handoff(&old.id, &ask).await?;
        let s = self
            .summary(&old.id)?
            .context("original session vanished")?;
        ensure!(
            s.shared && s.status == SessionStatus::Waiting,
            "original session is no longer idle"
        );
        let (seq, last_text) = self
            .lock()
            .store
            .last_user_message(&old.id)?
            .context("handoff was not delivered")?;
        ensure!(
            last_text.trim() == ask,
            "original received new work during handoff"
        );
        let held = {
            let _gate = self.prompt_gate.lock().unwrap_or_else(|p| p.into_inner());
            let mut entries = self.entries();
            let e = entries
                .get_mut(&old.id)
                .context("handoff no longer pending")?;
            self.claim_replacement_prompts(&old.id, e)?
        };
        if let Some(prompt) = &held {
            self.publish_prompt_handoff(&old.id, prompt);
        }
        let mut text = held.map_or_else(
            || "Read the handoff note and be ready to continue when asked.".to_owned(),
            |p| p.text,
        );
        if let Some(dir) = state_folder {
            text = format!(
                "Read {} and {} first, and restart your background waits.\n\n{text}",
                dir.join("HANDOFF.md").display(),
                dir.join("log.md").display()
            );
        }
        // A cache decision can accumulate several long pastes. Keep the note
        // inline as the first background and use the existing long-message
        // upload path for an oversized combined task.
        let text = if text.chars().count() + note.chars().count() + playbook_chars
            > crate::prompts::MAX_PROMPT_CHARS - 512
        {
            let path = self.save_upload(&old.id, "fresh-message.md", text.as_bytes())?;
            format!(
                "Read all of the held prompt(s) in {} and treat them as the next message.",
                path.display()
            )
        } else {
            text
        };
        let first = notes::with_background(
            &format!("Handoff from session {}:\n{note}", old.id),
            Some(&text),
        );
        let owner = self.session_owner(&old.id);
        // Preserve the actual agent/model, not a fresh routing or quota substitution.
        let size = (old.model.is_some() || old.effort.is_some()).then(|| {
            styr_core::size::SizeChoice::explicit(
                old.agent,
                old.model.as_deref(),
                old.effort.as_deref(),
            )
        });

        let area = if is_lead {
            None
        } else {
            self.lock().store.session_area(&old.id)?
        };
        let d = self.clone();
        let old_id = old.id.clone();
        let agent = old.agent;
        let lead_name = s.name.as_deref().map(super::repos::normalize_lead_name);
        let replacement = tokio::task::spawn_blocking(move || -> Result<SessionId> {
            // The replacement takes over the old session's goal slot.
            let new = super::goal_limits::scoped(
                super::goal_limits::LaunchOrigin::Replaces {
                    old: old_id.clone(),
                },
                || {
                    d.launch_at_with_role(
                        agent,
                        cwd,
                        Some(first),
                        "cli".into(),
                        None,
                        owner.as_deref(),
                        crate::launcher::random_hex(),
                        size,
                        None,
                        None,
                        false,
                        role,
                        lead_name.as_deref(),
                        open,
                    )
                },
            )?;
            let setup = || -> Result<()> {
                if let Some((repo, area)) = area {
                    d.lock().store.set_session_area(&new, &repo, &area)?;
                }
                // Serialize crew-link updates with other fresh starts and opt-ins.
                // Its lead may have been replaced while the helper collected its note.
                let _gate = d.prompt_gate.lock().unwrap_or_else(|p| p.into_inner());
                let parent = d.started_by_agent(&old_id);
                // The owner's choice for the old session, off included, outranks the
                // new-session default the successor was just created with.
                let auto = d.auto_fresh_setting(&old_id);
                d.lock()
                    .store
                    .set_meta(&format!("auto_fresh.{new}"), &serde_json::to_string(&auto)?)?;
                d.move_fresh_crew(&old_id, &new, agent, parent.as_ref())
            };
            if let Err(err) = setup() {
                // Never leave two live sessions with one note: undo and end the new one.
                d.rollback_fresh_launch(&old_id, &new, agent);
                return Err(err);
            }
            Ok(new)
        })
        .await??;
        Ok((replacement, seq))
    }

    fn replacement_ready(&self, id: &SessionId, replacement: &SessionId) -> Result<bool> {
        let Some(new) = self.summary(replacement)? else {
            return Ok(false);
        };
        let alive = new.shared && new.status != SessionStatus::Done;
        if !self.lock().store.fresh_handoff_received(replacement, id)? {
            return Ok(false);
        }
        let mut entries = self.entries();
        let e = entries.get_mut(id).context("no replacement")?;
        if e.state.replacement.as_ref() != Some(replacement) {
            return Ok(false);
        }
        if e.state.replacement_ready {
            return Ok(alive);
        }
        e.state.replacement_ready = true;
        if let Some(batch) = &e.prompt_batch {
            let offers = self.lock().store.prompt_dispatches(id)?;
            e.state.moved_prompt_ids = offers
                .iter()
                .find(|offer| &offer.batch == batch)
                .map(|offer| {
                    offer
                        .prompt
                        .members()
                        .iter()
                        .filter_map(|p| p.id.clone())
                        .collect()
                })
                .unwrap_or_default();
        }
        self.save_pending(id, e)?;
        drop(entries);
        self.notify_session_changed(id);
        Ok(alive)
    }

    pub(crate) fn confirm_fresh(&self, id: &SessionId, replacement: &SessionId) -> Result<()> {
        // No gate held across end_session, which calls set_sharing and clears state.
        let _gate = self.prompt_gate.lock().unwrap_or_else(|p| p.into_inner());
        let seq = {
            let entries = self.entries();
            let e = entries.get(id).context("no fresh replacement to confirm")?;
            ensure!(
                e.state.replacement.as_ref() == Some(replacement),
                "replacement does not match"
            );
            e.handoff_seq.context("handoff not complete")?
        };
        ensure!(
            self.replacement_ready(id, replacement)?,
            "wait until the replacement takes its first message"
        );
        let old = self.summary(id)?.context("original session vanished")?;
        let (last_user, assigned) = {
            let g = self.lock();
            (
                g.store.last_user_message_seq(id)?,
                g.store.assigned_task(id)?.is_some(),
            )
        };
        ensure!(
            old.status == SessionStatus::Waiting
                && last_user == Some(seq)
                && !self.has_pending_prompt_work(id)
                && !self.peer_is_busy(id)
                && !assigned,
            "the original session has new work; it was left open"
        );
        if let Some(e) = self.entries().get_mut(id)
            && let Some(batch) = &e.prompt_batch
        {
            self.lock().store.finish_prompt_dispatch(id, batch)?;
            e.prompt_batch = None;
        }
        self.end_session(id)?;
        // The prompts now live in the replacement; drop the held copy.
        self.clear_long_session(id);
        Ok(())
    }

    fn lead_has_queued_task(&self, s: &SessionSummary) -> Result<bool> {
        let Some(parent) = self.started_by_agent(&s.id) else {
            return Ok(false);
        };
        Ok(self.lock().store.tasks()?.iter().any(|task| {
            task.state == styr_core::phone::TaskState::Queued
                && task.created_by == format!("agent:{parent}")
                && s.cwd
                    .as_ref()
                    .is_some_and(|cwd| cwd == Path::new(&task.folder))
        }))
    }
}

/// Returns whether the wakeup was a TurnEnded event for a watched session.
async fn receive_fresh_update(
    bus: &mut tokio::sync::broadcast::Receiver<super::BusMsg>,
    sessions: &[&SessionId],
) -> Result<bool> {
    use super::BusMsg;
    use tokio::sync::broadcast::error::RecvError;

    loop {
        match bus.recv().await {
            Ok(BusMsg::SessionChanged(change)) if sessions.contains(&&change.id) => {
                return Ok(false);
            }
            Ok(BusMsg::Event(event)) if sessions.contains(&&event.session) => {
                return Ok(matches!(event.kind, EventKind::TurnEnded { .. }));
            }
            Ok(_) => {}
            Err(RecvError::Lagged(_)) => return Ok(false),
            Err(err) => return Err(err.into()),
        }
    }
}

pub(crate) async fn run(d: Arc<Daemon>, stop: tokio::sync::watch::Receiver<bool>) {
    run_with_open(d, stop, crate::launcher::open_terminal).await;
}

async fn run_with_open<F>(d: Arc<Daemon>, mut stop: tokio::sync::watch::Receiver<bool>, open: F)
where
    F: FnOnce(&str, &Path, &str, &str, Option<&str>) -> Result<&'static str>
        + Clone
        + Send
        + Sync
        + 'static,
{
    loop {
        let work = {
            let entries = d.entries();
            entries
                .iter()
                .filter_map(|(id, e)| {
                    if e.state.preparing {
                        return None;
                    }
                    let expired = (e.restored && e.state.replacement.is_none())
                        || e.state
                            .cache
                            .as_ref()
                            .is_some_and(|c| c.deadline_ms <= now_ms());
                    if expired {
                        Some((id.clone(), 0, None))
                    } else if e.state.replacement.is_some() {
                        Some((id.clone(), 1, e.state.replacement.clone()))
                    } else if !e.auto_attempted
                        && e.auto_ok
                        && e.state.warning.is_some()
                        && e.state.cache.is_none()
                        && e.state.replacement.is_none()
                    {
                        Some((id.clone(), 2, None))
                    } else {
                        None
                    }
                })
                .collect::<Vec<_>>()
        };
        for (id, action, replacement) in work {
            match action {
                0 => {
                    let _gate = d.prompt_gate.lock().unwrap_or_else(|p| p.into_inner());
                    let expired = d.entries().get(&id).is_some_and(|e| {
                        !e.state.preparing
                            && e.state.replacement.is_none()
                            && (e.restored
                                || e.state
                                    .cache
                                    .as_ref()
                                    .is_some_and(|c| c.deadline_ms <= now_ms()))
                    });
                    if expired && let Err(err) = d.resume_cache_locked(&id) {
                        tracing::warn!(%id, %err, "resuming held prompts");
                    }
                }
                1 => {
                    let new = replacement.unwrap();
                    if d.replacement_ready(&id, &new).unwrap_or(false) {
                        if d.entries().get(&id).is_some_and(|e| e.auto_attempted)
                            && d.can_auto_fresh(&id)
                        {
                            if let Err(err) = d.confirm_fresh(&id, &new) {
                                let mut entries = d.entries();
                                if let Some(e) = entries.get_mut(&id) {
                                    e.auto_attempted = false;
                                    e.state.error = Some(format!("Original left open: {err:#}"));
                                    let _ = d.save_pending(&id, e);
                                }
                                drop(entries);
                                d.notify_session_changed(&id);
                            }
                        }
                    } else if d
                        .summary(&new)
                        .ok()
                        .flatten()
                        .is_none_or(|s| s.status == SessionStatus::Done || !s.shared)
                    {
                        let _gate = d.prompt_gate.lock().unwrap_or_else(|p| p.into_inner());
                        // No first prompt was accepted. Restore the old crew
                        // and resume the held prompts in the original.
                        if let Some(old) = d.summary(&id).ok().flatten().filter(|s| s.shared) {
                            let parent = d.started_by_agent(&id);
                            let _ = d.lock().store.delete_meta(&format!("fresh_successor.{id}"));
                            let _ = d.move_fresh_crew(&new, &id, old.agent, parent.as_ref());
                        }
                        let (batch, received) = {
                            let mut entries = d.entries();
                            if let Some(e) = entries.get_mut(&id) {
                                let received = e.state.replacement_ready;
                                e.state.error = Some(
                                    if e.state.replacement_ready {
                                        "Replacement closed before taking over; original left open."
                                    } else {
                                        "Replacement did not start; original left open."
                                    }
                                    .into(),
                                );
                                e.state.replacement = None;
                                e.state.replacement_ready = false;
                                e.state.moved_prompt_ids.clear();
                                (e.prompt_batch.take(), received)
                            } else {
                                (None, false)
                            }
                        };
                        if let Some(batch) = batch {
                            if received {
                                if let Err(error) =
                                    d.lock().store.finish_prompt_dispatch(&id, &batch)
                                {
                                    tracing::warn!(%id, %error, "could not retire replacement prompts");
                                }
                            } else {
                                d.review_replacement_prompts(&id, Some(&batch));
                            }
                        }
                        let _ = d.lock().store.delete_meta(&format!("fresh_pending.{id}"));
                        d.notify_session_changed(&id);
                    }
                }
                _ => {
                    if !d.can_auto_fresh(&id)
                        || !d.summary(&id).ok().flatten().is_some_and(|s| {
                            s.status == SessionStatus::Waiting
                                && s.long_session.is_some_and(|e| e.warning.is_some())
                        })
                    {
                        continue;
                    }
                    let d = d.clone();
                    let open = open.clone();
                    // Claim in fresh_with under the prompt gate; no overlapping handoffs.
                    tokio::spawn(async move {
                        if let Err(err) = d.fresh_with(&id, None, true, open).await {
                            tracing::debug!(%id, %err, "automatic fresh start deferred");
                        }
                    });
                }
            }
        }
        tokio::select! {
            _ = stop.wait_for(|v| *v) => return,
            _ = tokio::time::sleep(Duration::from_secs(1)) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{store::Store, terminals::TerminalAction};
    use styr_core::event::{Origin, StartKind, TurnEndReason};

    fn daemon() -> Arc<Daemon> {
        Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap()
    }

    /// Fake native session and fake wrapper; no installed agent, terminal,
    /// provider configuration or real Styrman home is accessed.
    fn fake_session(d: &Daemon, cwd: &Path, name: &str, wrapped: bool) -> SessionId {
        let native = NativeSessionRef::new(AgentKind::Claude, name);
        let update = SessionUpdate {
            cwd: Some(cwd.to_path_buf()),
            model: Some("claude-opus".into()),
            ..SessionUpdate::for_native(native.clone())
        };
        let (id, _) = d
            .ingest(
                &update,
                EventSource::Hook,
                vec![EventKind::SessionStarted {
                    agent: AgentKind::Claude,
                    native: native.clone(),
                    cwd: Some(cwd.to_path_buf()),
                    model: Some("claude-opus".into()),
                    workspace_roots: vec![],
                    title: None,
                    start: StartKind::New,
                }],
            )
            .unwrap();
        d.set_sharing(&native, true).unwrap();
        // Avoid git operations in tests; this is the fake area's identity.
        d.lock()
            .store
            .set_session_area(&id, "fake-repo", ".")
            .unwrap();
        if wrapped {
            d.terminals.link(&id, name);
        }
        id
    }

    fn update(d: &Daemon, id: &SessionId) -> SessionUpdate {
        let s = d.summary(id).unwrap().unwrap();
        SessionUpdate::for_native(NativeSessionRef::new(s.agent, s.native_id))
    }
    fn user(text: &str, device: &str) -> EventKind {
        EventKind::UserMessage {
            text: text.to_owned(),
            origin: Origin::Remote(device.into()),
            prompt_id: None,
        }
    }
    fn ended(text: &str) -> EventKind {
        EventKind::TurnEnded {
            turn: None,
            reason: TurnEndReason::EndTurn,
            last_message: Some(text.into()),
        }
    }
    fn ingest(d: &Daemon, id: &SessionId, events: Vec<EventKind>) {
        d.ingest(&update(d, id), EventSource::Hook, events).unwrap();
    }
    fn measured(d: &Daemon, id: &SessionId, turn: u64, n: u64, input: u64) {
        let cursor = super::super::tokens::Cursor::default();
        let sample = super::super::tokens::Sample {
            key: format!("turn-{turn}"),
            turn,
            model: Some("claude-opus".into()),
            at: now_ms(),
            tokens: Tokens {
                input,
                cache_read: n - input,
                ..Default::default()
            },
        };
        d.lock()
            .store
            .save_token_samples(id, &cursor, &[sample])
            .unwrap();
    }
    fn idle(d: &Daemon, id: &SessionId, old: bool) {
        ingest(d, id, vec![ended("done")]);
        if old {
            // Advance the fake session's idle age without sleeping five minutes.
            d.lock()
                .store
                .append(id, EventSource::Hook, ended("done"), now_ms() - 360_001)
                .unwrap();
        }
    }
    fn notices(d: &Daemon, id: &SessionId) -> usize {
        d.events(id, 0, 500)
            .unwrap()
            .iter()
            .filter(|e| {
                matches!(
                    &e.kind, EventKind::Notice { text, .. } if text.starts_with("Long session:")
                )
            })
            .count()
    }
    fn offer(d: &Daemon, id: &SessionId) -> CacheOffer {
        d.summary(id)
            .unwrap()
            .unwrap()
            .long_session
            .unwrap()
            .cache
            .unwrap()
    }

    /// The default cost threshold is $2.00; pin the old $0.50 so small fake turns can cross it.
    fn low_cost_threshold(d: &Daemon, dir: &Path) {
        d.reload_push(Some(dir)).unwrap();
        d.long_session_config(Some(("cost-per-turn".into(), "0.50".into())))
            .unwrap();
    }

    #[test]
    fn default_cost_threshold_is_two_dollars() {
        assert_eq!(Config::default().cost_per_turn, 2.00);
    }

    #[tokio::test]
    async fn warnings_only_after_turn_and_once_per_crossing() {
        let dir = tempfile::tempdir().unwrap();
        let d = daemon();
        low_cost_threshold(&d, dir.path());
        let id = fake_session(&d, dir.path(), "warning", false);
        ingest(&d, &id, vec![user("task", "phone")]);
        measured(&d, &id, 1, 130_000, 0);
        d.assess_long_session(&id);
        assert_eq!(notices(&d, &id), 0, "no warning during a turn");
        assert!(d.summary(&id).unwrap().unwrap().long_session.is_none());
        idle(&d, &id, false);
        d.assess_long_session(&id);
        d.assess_long_session(&id);
        assert_eq!(notices(&d, &id), 1);
        assert!(
            d.summary(&id)
                .unwrap()
                .unwrap()
                .long_session
                .unwrap()
                .warning
                .unwrap()
                .contains("65%")
        );
        ingest(&d, &id, vec![user("next", "phone")]);
        assert!(
            d.summary(&id).unwrap().unwrap().long_session.is_none(),
            "idle offer is hidden mid-turn"
        );
        measured(&d, &id, 2, 5_000, 0);
        idle(&d, &id, false);
        d.assess_long_session(&id);
        assert!(d.summary(&id).unwrap().unwrap().long_session.is_none());
        // Independently trigger last-turn cost; 110k uncached input costs $0.55,
        // below the 60% window threshold but above the $0.50 cost threshold.
        ingest(&d, &id, vec![user("costly", "phone")]);
        measured(&d, &id, 3, 110_000, 110_000);
        idle(&d, &id, false);
        d.assess_long_session(&id);
        d.assess_long_session(&id);
        assert_eq!(notices(&d, &id), 2);
        assert!(
            d.summary(&id)
                .unwrap()
                .unwrap()
                .long_session
                .unwrap()
                .warning
                .unwrap()
                .contains("$0.55")
        );
    }

    #[tokio::test]
    async fn cold_cache_holds_and_resume_batches_with_ids() {
        let dir = tempfile::tempdir().unwrap();
        let d = daemon();
        let id = fake_session(&d, dir.path(), "cold", false);
        measured(&d, &id, 1, 60_000, 0);
        idle(&d, &id, true);
        let mut wait = tokio::spawn({
            let d = d.clone();
            let id = id.clone();
            async move { d.wait_for_prompt(&id, Duration::from_secs(5)).await }
        });
        tokio::task::yield_now().await;
        assert_eq!(
            d.send_prompt(&id, "first", "phone".into(), Some("p1".into()))
                .unwrap(),
            Delivery::Queued(1)
        );
        let c = offer(&d, &id);
        assert_eq!(c.context_tokens, 60_000);
        assert!((c.resume_usd.unwrap() - 0.30).abs() < 0.0001);
        assert_eq!(
            d.send_prompt(&id, "second", "phone".into(), Some("p2".into()))
                .unwrap(),
            Delivery::Queued(2)
        );
        assert_eq!(
            d.send_prompt(&id, "first", "phone".into(), Some("p1".into()))
                .unwrap(),
            Delivery::Queued(1)
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(20), &mut wait)
                .await
                .is_err()
        );
        d.decide_cache(&id, &c.id, false).await.unwrap();
        let p = wait.await.unwrap().unwrap();
        assert_eq!(p.text, "first\n\nsecond");
        assert_eq!(
            p.parts
                .iter()
                .filter_map(|p| p.id.as_deref())
                .collect::<Vec<_>>(),
            ["p1", "p2"]
        );
        assert!(
            d.decide_cache(&id, &c.id, false).await.is_err(),
            "old decisions cannot be replayed"
        );
    }

    fn fake_open(_: &str, _: &Path, _: &str, _: &str, _: Option<&str>) -> Result<&'static str> {
        Ok("fake terminal")
    }
    async fn answer_handoff(
        d: &Daemon,
        id: &SessionId,
        rx: tokio::sync::oneshot::Receiver<TerminalAction>,
    ) {
        let action = tokio::time::timeout(Duration::from_secs(5), rx)
            .await
            .unwrap()
            .unwrap();
        let TerminalAction::Type(ask) = action else {
            panic!("expected handoff prompt: {action:?}")
        };
        assert!(ask.contains("paths to your plan and log files"));
        if let Some(folder) = d.summary(id).unwrap().unwrap().fresh_state_folder {
            assert!(ask.contains(&folder.join("HANDOFF.md").display().to_string()));
            assert!(ask.contains("Update "));
        }
        let p = d
            .claim_terminal_prompt(id, &ask)
            .unwrap()
            .expect("claimed fake typed prompt");
        assert_eq!(p.text, ask);
        ingest(
            d,
            id,
            vec![
                EventKind::UserMessage {
                    text: p.text,
                    origin: Origin::Remote(p.device),
                    prompt_id: p.id,
                },
                ended("Finished step one. Plan: plan.md. Log: log.md."),
            ],
        );
    }
    fn take_first(d: &Daemon, id: &SessionId) -> String {
        let p = d
            .terminals
            .take_queued(id)
            .expect("new session's first message");
        let text = p.text;
        assert!(text.contains("Finished step one. Plan: plan.md. Log: log.md."));
        ingest(d, id, vec![user(&text, "cli")]);
        text
    }

    #[tokio::test]
    async fn manual_fresh_moves_crew_and_only_ends_after_confirm() {
        let dir = tempfile::tempdir().unwrap();
        let d = daemon();
        let lead = fake_session(&d, dir.path(), "old-lead", true);
        let helper = fake_session(&d, dir.path(), "child", false);
        d.remember_helper(&lead, AgentKind::Claude, &helper);
        let borrowed = fake_session(&d, dir.path(), "borrowed", false);
        ingest(
            &d,
            &borrowed,
            vec![user("review", &format!("agent:{lead}")), ended("reviewed")],
        );
        assert_eq!(d.helper_of(&borrowed), Some(lead.clone()));
        d.set_auto_fresh(&lead, false, None).unwrap();
        measured(&d, &lead, 1, 130_000, 0);
        idle(&d, &lead, false);
        d.assess_long_session(&lead);
        assert!(!d.can_auto_fresh(&lead));
        let rx = d.terminals.attach("old-lead");
        let (new, ()) = tokio::join!(
            d.fresh_with(&lead, None, false, fake_open),
            answer_handoff(&d, &lead, rx)
        );
        let new = new.unwrap();
        let s = d.summary(&new).unwrap().unwrap();
        assert_eq!(s.agent, AgentKind::Claude);
        assert_eq!(s.cwd.as_deref(), Some(dir.path()));
        assert_eq!(s.helper_of, None, "replacement lead is top-level");
        assert_eq!(d.started_by_agent(&new), None);
        assert_eq!(d.helper_of(&helper), Some(new.clone()));
        assert_eq!(d.started_by_agent(&helper), Some(new.clone()));
        assert_eq!(d.helper_of(&borrowed), Some(new.clone()));
        assert_eq!(
            d.started_by_agent(&borrowed),
            None,
            "borrowed user session stays user-owned"
        );
        let mut closing = d.terminals.attach("old-lead");
        assert!(
            d.confirm_fresh(&lead, &new).is_err(),
            "not until the new agent takes the note"
        );
        take_first(&d, &new);
        assert!(d.prompted_by_agent(&new).is_none());
        // Even an agent-origin first message attributed to the old lead must
        // not make the replacement its own descendant.
        ingest(&d, &new, vec![user("Continue", &format!("agent:{lead}"))]);
        assert_eq!(d.helper_of(&new), None);
        assert!(d.prompted_by_agent(&new).is_none());
        assert!(d.summary(&lead).unwrap().unwrap().shared);
        assert!(closing.try_recv().is_err(), "not ended on creation");
        d.confirm_fresh(&lead, &new).unwrap();
        assert!(matches!(closing.await.unwrap(), TerminalAction::End));
        assert!(!d.summary(&lead).unwrap().unwrap().shared);
    }

    #[tokio::test]
    async fn cache_fresh_moves_held_prompt_into_first_message() {
        let dir = tempfile::tempdir().unwrap();
        let d = daemon();
        let old = fake_session(&d, dir.path(), "cache-fresh", true);
        measured(&d, &old, 1, 60_000, 0);
        idle(&d, &old, true);
        let rx = d.terminals.attach("cache-fresh");
        assert_eq!(
            d.send_prompt(&old, "Do the next test", "phone".into(), Some("p1".into()))
                .unwrap(),
            Delivery::Queued(1)
        );
        d.send_prompt(&old, "A message without a wire id", "phone".into(), None)
            .unwrap();
        let c = offer(&d, &old);
        let (new, ()) = tokio::join!(
            d.fresh_with(&old, Some(&c.id), false, fake_open),
            answer_handoff(&d, &old, rx)
        );
        let new = new.unwrap();
        assert!(d.summary(&old).unwrap().unwrap().shared);
        assert!(take_first(&d, &new).contains("Do the next test"));
        assert!(d.replacement_ready(&old, &new).unwrap());
        assert_eq!(
            d.summary(&old)
                .unwrap()
                .unwrap()
                .long_session
                .unwrap()
                .moved_prompt_ids,
            ["p1"]
        );
        assert!(d.summary(&old).unwrap().unwrap().shared);
    }

    /// Makes `id` look as old as `age_ms` to the daily restart check.
    fn aged(d: &Daemon, id: &SessionId, age_ms: i64) {
        d.lock()
            .store
            .set_session_created_for_test(id, now_ms() - age_ms)
            .unwrap();
    }

    #[tokio::test]
    async fn daily_restart_is_due_only_a_day_after_the_lead_started() {
        let dir = tempfile::tempdir().unwrap();
        let d = daemon();
        let lead = fake_session(&d, dir.path(), "timed-lead", false);
        d.mark_lead(&lead, "Lead").unwrap();
        ingest(&d, &lead, vec![ended("first turn")]);
        let born = d.summary(&lead).unwrap().unwrap().created_ms;
        // Injected clock: one millisecond short is quiet, a full day sends.
        assert!(!d.daily_restart_at(&lead, born + DAILY_RESTART_MS - 1).unwrap());
        assert_eq!(d.prompts.queued(&lead), 0);
        assert!(d.daily_restart_at(&lead, born + DAILY_RESTART_MS).unwrap());
        assert_eq!(d.prompts.queued(&lead), 1);
        // Delivered and answered; the next prompt waits a full day from the last one.
        let sent = d
            .wait_for_prompt(&lead, Duration::from_millis(50))
            .await
            .unwrap();
        assert_eq!(sent.text, DAILY_RESTART_PROMPT);
        assert!(
            !d.daily_restart_at(&lead, born + 2 * DAILY_RESTART_MS - 1)
                .unwrap()
        );
        // The cooldown boundary, read straight from the marker claim (the
        // delivered row stays until the agent's dispatch finishes).
        assert!(d.claim_daily_restart(&lead, born + 2 * DAILY_RESTART_MS - 1).unwrap().is_none());
        assert!(d.claim_daily_restart(&lead, born + 2 * DAILY_RESTART_MS).unwrap().is_some());
    }

    #[tokio::test]
    async fn daily_restart_is_sent_at_turn_end_once_a_day() {
        let dir = tempfile::tempdir().unwrap();
        let d = daemon();
        let lead = fake_session(&d, dir.path(), "wired-lead", false);
        d.mark_lead(&lead, "Lead").unwrap();
        ingest(&d, &lead, vec![ended("young")]);
        assert_eq!(d.prompts.queued(&lead), 0);
        aged(&d, &lead, DAILY_RESTART_MS + 60_000);
        ingest(&d, &lead, vec![ended("old")]);
        let sent = d
            .wait_for_prompt(&lead, Duration::from_millis(50))
            .await
            .unwrap();
        assert_eq!(sent.text, DAILY_RESTART_PROMPT);
        ingest(&d, &lead, vec![ended("again")]);
        assert_eq!(d.prompts.queued(&lead), 0);
    }

    #[tokio::test]
    async fn daily_restart_waits_while_a_goal_helper_is_working() {
        let dir = tempfile::tempdir().unwrap();
        let d = daemon();
        let lead = fake_session(&d, dir.path(), "helped-lead", false);
        d.mark_lead(&lead, "Lead").unwrap();
        let helper = fake_session(&d, dir.path(), "helped-child", false);
        d.remember_helper(&lead, AgentKind::Claude, &helper);
        aged(&d, &lead, DAILY_RESTART_MS + 60_000);
        ingest(&d, &helper, vec![user("step", "cli")]);
        ingest(&d, &lead, vec![ended("waiting on the helper")]);
        assert_eq!(d.prompts.queued(&lead), 0);
        // Not recorded as sent, so the next turn end retries.
        ingest(&d, &helper, vec![ended("helper done")]);
        ingest(&d, &lead, vec![ended("retry")]);
        let sent = d
            .wait_for_prompt(&lead, Duration::from_millis(50))
            .await
            .unwrap();
        assert_eq!(sent.text, DAILY_RESTART_PROMPT);
    }

    #[tokio::test]
    async fn daily_restart_never_goes_to_a_session_that_is_not_a_lead() {
        let dir = tempfile::tempdir().unwrap();
        let d = daemon();
        let plain = fake_session(&d, dir.path(), "plain-old", false);
        aged(&d, &plain, DAILY_RESTART_MS + 60_000);
        ingest(&d, &plain, vec![ended("old but not a lead")]);
        assert_eq!(d.prompts.queued(&plain), 0);
        assert!(!d.daily_restart_at(&plain, now_ms()).unwrap());
    }

    fn interrupted() -> EventKind {
        EventKind::TurnEnded {
            turn: None,
            reason: TurnEndReason::Interrupted,
            last_message: None,
        }
    }

    #[tokio::test]
    async fn daily_restart_marker_is_claimed_once_per_day_under_one_lock() {
        let dir = tempfile::tempdir().unwrap();
        let d = daemon();
        let lead = fake_session(&d, dir.path(), "claim-lead", false);
        d.mark_lead(&lead, "Lead").unwrap();
        let now = now_ms();
        // Two turn ends racing for the same day: one claim wins, the other sees the marker.
        assert!(d.claim_daily_restart(&lead, now).unwrap().is_some());
        assert!(d.claim_daily_restart(&lead, now).unwrap().is_none());
        assert!(
            d.claim_daily_restart(&lead, now + DAILY_RESTART_MS - 1)
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn failed_daily_restart_releases_only_its_own_marker() {
        let dir = tempfile::tempdir().unwrap();
        let d = daemon();
        let lead = fake_session(&d, dir.path(), "release-lead", false);
        d.mark_lead(&lead, "Lead").unwrap();
        let now = now_ms();
        let first = d.claim_daily_restart(&lead, now).unwrap().unwrap();
        // A day later a newer reminder claims the marker.
        let later = now + DAILY_RESTART_MS;
        assert!(d.claim_daily_restart(&lead, later).unwrap().is_some());
        // The stale attempt fails now: it must not erase the newer cooldown.
        d.release_daily_restart(&lead, &first);
        assert!(d.claim_daily_restart(&lead, later + 1).unwrap().is_none());
        // Releasing the current marker does reopen the day.
        let current = d.lock().store.meta(&format!("daily_restart.{lead}")).unwrap().unwrap();
        d.release_daily_restart(&lead, &current);
        assert!(d.claim_daily_restart(&lead, later + 2).unwrap().is_some());
    }

    #[tokio::test]
    async fn daily_restart_never_answers_an_interrupt() {
        let dir = tempfile::tempdir().unwrap();
        let d = daemon();
        let lead = fake_session(&d, dir.path(), "stopped-lead", false);
        d.mark_lead(&lead, "Lead").unwrap();
        aged(&d, &lead, DAILY_RESTART_MS + 60_000);
        ingest(&d, &lead, vec![interrupted()]);
        assert_eq!(d.prompts.queued(&lead), 0);
        ingest(&d, &lead, vec![ended("after the stop")]);
        assert_eq!(d.prompts.queued(&lead), 1);
    }

    #[tokio::test]
    async fn daily_restart_yields_to_owner_prompts_in_every_queue() {
        let dir = tempfile::tempdir().unwrap();
        let d = daemon();
        let lead = fake_session(&d, dir.path(), "owner-lead", false);
        d.mark_lead(&lead, "Lead").unwrap();
        ingest(&d, &lead, vec![ended("idle")]);
        let born = d.summary(&lead).unwrap().unwrap().created_ms;
        // Terminal queue: an owner prompt waiting for the wrapper.
        d.terminals
            .enqueue(&lead, QueuedPrompt::new("owner in terminal", "phone".into(), None));
        assert!(!d.daily_restart_at(&lead, born + DAILY_RESTART_MS).unwrap());
        assert!(d.terminals.take_queued(&lead).is_some());
        // Hook queue: an owner prompt arrives after the eligibility checks.
        let marker = d.claim_daily_restart(&lead, born + DAILY_RESTART_MS).unwrap().unwrap();
        d.send_prompt(&lead, "owner in hook queue", "phone".into(), None)
            .unwrap();
        // The reminder rechecks under the prompt gate, drops out, and frees its marker.
        assert!(!d.deliver_daily_restart(&lead, &marker).unwrap());
        assert!(
            d.claim_daily_restart(&lead, born + DAILY_RESTART_MS + 1)
                .unwrap()
                .is_some()
        );
    }

    #[tokio::test]
    async fn same_terminal_new_conversation_restarts_the_daily_age() {
        let dir = tempfile::tempdir().unwrap();
        let d = daemon();
        let lead = fake_session(&d, dir.path(), "clear-lead", true);
        d.mark_lead(&lead, "Lead").unwrap();
        aged(&d, &lead, DAILY_RESTART_MS + 60_000);
        // `/clear` in the same terminal: a new native id on the same row.
        let native = NativeSessionRef::new(AgentKind::Claude, "clear-lead-2");
        assert!(d.continue_in_terminal(AgentKind::Claude, "clear-lead", &native).unwrap());
        ingest(&d, &lead, vec![ended("after clear")]);
        assert_eq!(d.prompts.queued(&lead), 0);
        let cleared = now_ms();
        assert!(!d.daily_restart_at(&lead, cleared + DAILY_RESTART_MS - 60_000).unwrap());
        assert!(d.daily_restart_at(&lead, cleared + DAILY_RESTART_MS).unwrap());
    }

    #[tokio::test]
    async fn helper_cold_cache_automatically_resumes() {
        let dir = tempfile::tempdir().unwrap();
        let d = daemon();
        let lead = fake_session(&d, dir.path(), "lead", false);
        let id = fake_session(&d, dir.path(), "helper", false);
        d.remember_helper(&lead, AgentKind::Claude, &id);
        measured(&d, &id, 1, 60_000, 0);
        idle(&d, &id, true);
        d.send_prompt(&id, "next task", "phone".into(), None)
            .unwrap();
        assert!(d.summary(&id).unwrap().unwrap().long_session.is_none());
        assert_eq!(
            d.wait_for_prompt(&id, Duration::from_millis(50))
                .await
                .unwrap()
                .text,
            "next task"
        );
    }

    #[tokio::test]
    async fn expired_cache_offer_resumes() {
        let dir = tempfile::tempdir().unwrap();
        let d = daemon();
        let id = fake_session(&d, dir.path(), "timeout", false);
        measured(&d, &id, 1, 60_000, 0);
        idle(&d, &id, true);
        d.send_prompt(&id, "held", "phone".into(), None).unwrap();
        d.entries()
            .get_mut(&id)
            .unwrap()
            .state
            .cache
            .as_mut()
            .unwrap()
            .deadline_ms = now_ms() - 1;
        let (stop, rx) = tokio::sync::watch::channel(false);
        let manager = tokio::spawn(run_with_open(d.clone(), rx, fake_open));
        assert_eq!(
            d.wait_for_prompt(&id, Duration::from_secs(2))
                .await
                .unwrap()
                .text,
            "held"
        );
        stop.send(true).unwrap();
        manager.await.unwrap();
    }

    async fn wait_replacement(d: &Daemon, old: &SessionId) -> SessionId {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(new) = d
                    .summary(old)
                    .unwrap()
                    .unwrap()
                    .long_session
                    .and_then(|s| s.replacement)
                {
                    return new;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn helper_auto_between_tasks() {
        let dir = tempfile::tempdir().unwrap();
        let d = daemon();
        let lead = fake_session(&d, dir.path(), "lead-auto", false);
        let id = fake_session(&d, dir.path(), "helper-auto", true);
        d.remember_helper(&lead, AgentKind::Claude, &id);
        measured(&d, &id, 1, 130_000, 0);
        idle(&d, &id, false);
        d.assess_long_session(&id);
        let ask = d.terminals.attach("helper-auto");
        let (stop, rx) = tokio::sync::watch::channel(false);
        let manager = tokio::spawn(run_with_open(d.clone(), rx, fake_open));
        answer_handoff(&d, &id, ask).await;
        let new = wait_replacement(&d, &id).await;
        assert_eq!(d.helper_of(&new), Some(lead));
        let closing = d.terminals.attach("helper-auto");
        take_first(&d, &new);
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(5), closing)
                .await
                .unwrap()
                .unwrap(),
            TerminalAction::End
        ));
        assert!(!d.summary(&id).unwrap().unwrap().shared);
        stop.send(true).unwrap();
        manager.await.unwrap();
    }

    #[tokio::test]
    async fn opted_in_lead_auto_moves_helpers_and_state_folder() {
        let dir = tempfile::tempdir().unwrap();
        let d = daemon();
        let lead = fake_session(&d, dir.path(), "opted-in", true);
        let helper = fake_session(&d, dir.path(), "opted-in-child", false);
        d.remember_helper(&lead, AgentKind::Claude, &helper);
        let folder = dir.path().join("state");
        d.set_auto_fresh(&lead, true, Some(folder.clone())).unwrap();
        measured(&d, &lead, 1, 130_000, 0);
        idle(&d, &lead, false);
        d.assess_long_session(&lead);
        let ask = d.terminals.attach("opted-in");
        let (stop, rx) = tokio::sync::watch::channel(false);
        let manager = tokio::spawn(run_with_open(d.clone(), rx, fake_open));
        answer_handoff(&d, &lead, ask).await;
        let new = wait_replacement(&d, &lead).await;
        let first = take_first(&d, &new);
        assert!(first.contains(&folder.join("HANDOFF.md").display().to_string()));
        assert!(first.contains(&folder.join("log.md").display().to_string()));
        assert!(first.contains("restart your background waits"));
        let s = d.summary(&new).unwrap().unwrap();
        assert!(s.auto_fresh);
        assert_eq!(s.fresh_state_folder, Some(folder));
        assert_eq!(s.helper_of, None);
        assert_eq!(d.helper_of(&helper), Some(new));
        let closing = d.terminals.attach("opted-in");
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(5), closing)
                .await
                .unwrap()
                .unwrap(),
            TerminalAction::End
        ));
        assert!(!d.summary(&lead).unwrap().unwrap().shared);
        stop.send(true).unwrap();
        manager.await.unwrap();
    }

    #[tokio::test]
    async fn cache_offer_and_deadline_survive_restart() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("fake.sqlite");
        let (id, first) = {
            let d = Daemon::open(Store::open(&db).unwrap(), vec![]).unwrap();
            let id = fake_session(&d, dir.path(), "persisted", false);
            measured(&d, &id, 1, 60_000, 0);
            idle(&d, &id, true);
            d.send_prompt(&id, "saved", "phone".into(), Some("p1".into()))
                .unwrap();
            let first = offer(&d, &id);
            (id, first)
        };
        let d = Daemon::open(Store::open(&db).unwrap(), vec![]).unwrap();
        assert_eq!(offer(&d, &id), first);
        assert_eq!(
            d.send_prompt(&id, "saved", "phone".into(), Some("p1".into()))
                .unwrap(),
            Delivery::Queued(1)
        );
        d.decide_cache(&id, &first.id, false).await.unwrap();
        assert_eq!(
            d.wait_for_prompt(&id, Duration::from_millis(100))
                .await
                .unwrap()
                .text,
            "saved"
        );
    }

    #[tokio::test]
    async fn prompt_recall_failed_replacement_places_claim_in_review() {
        let dir = tempfile::tempdir().unwrap();
        let d = daemon();
        let old = fake_session(&d, dir.path(), "fail-launch", true);
        measured(&d, &old, 1, 60_000, 0);
        idle(&d, &old, true);
        let rx = d.terminals.attach("fail-launch");
        d.send_app_prompt(&old, "keep this", "phone".into(), Some("p1".into()))
            .unwrap();
        let c = offer(&d, &old);
        let (result, ()) = tokio::join!(
            d.fresh_with(&old, Some(&c.id), false, |_, _, _, _, _| bail!(
                "fake launch unavailable"
            )),
            answer_handoff(&d, &old, rx)
        );
        assert!(result.is_err());
        assert!(d.summary(&old).unwrap().unwrap().shared);
        // An opener error cannot prove a wrapper never received its copy.
        assert!(d.terminals.queued(&old).is_empty());
        let reviews = d.prompt_reviews(&old).unwrap();
        assert_eq!(reviews.len(), 1);
        assert_eq!(reviews[0].text, "keep this");
        assert_eq!(reviews[0].prompt_ids, ["p1"]);
        assert!(matches!(
            d.recall_prompt(&old, "p1", "phone").unwrap(),
            crate::store::RecallResult::Handed
        ));
    }

    #[tokio::test]
    async fn queued_lead_task_defers_helper_auto_refresh() {
        let dir = tempfile::tempdir().unwrap();
        let d = daemon();
        let lead = fake_session(&d, dir.path(), "task-lead", false);
        let helper = fake_session(&d, dir.path(), "task-helper", true);
        d.remember_helper(&lead, AgentKind::Claude, &helper);
        measured(&d, &helper, 1, 130_000, 0);
        idle(&d, &helper, false);
        d.assess_long_session(&helper);
        d.lock()
            .store
            .add_task(
                "queued-task",
                &dir.path().to_string_lossy(),
                "next",
                &format!("agent:{lead}"),
                None,
                now_ms(),
            )
            .unwrap();
        assert!(
            d.fresh_with(&helper, None, true, fake_open)
                .await
                .unwrap_err()
                .to_string()
                .contains("work queued")
        );
        assert!(d.terminals.queued(&helper).is_empty());
        assert!(d.summary(&helper).unwrap().unwrap().shared);
    }

    #[tokio::test]
    async fn the_default_snapshots_into_new_sessions_only() {
        let dir = tempfile::tempdir().unwrap();
        let d = daemon();
        let open = fake_session(&d, dir.path(), "default-open", false);
        assert!(!d.auto_fresh_default());
        d.set_auto_fresh_default(true).unwrap();
        assert!(d.auto_fresh_default());
        // A session that was already open stays as it was, in the list too.
        assert!(!d.can_auto_fresh(&open));
        assert!(!d.summary(&open).unwrap().unwrap().auto_fresh);
        assert!(!d.summaries(false).unwrap().iter().find(|s| s.id == open).unwrap().auto_fresh);
        // One created after the switch takes it into its own record.
        let new = fake_session(&d, dir.path(), "default-new", false);
        assert!(d.can_auto_fresh(&new));
        assert!(d.summary(&new).unwrap().unwrap().auto_fresh);
        // Switching it off later does not reach either; an explicit choice does.
        d.set_auto_fresh_default(false).unwrap();
        assert!(d.can_auto_fresh(&new));
        d.set_auto_fresh(&new, false, None).unwrap();
        assert!(!d.can_auto_fresh(&new));
        d.set_auto_fresh_default(true).unwrap();
        assert!(!d.can_auto_fresh(&new));
        assert_eq!(d.long_context_percent(), 60.);
    }

    #[tokio::test]
    async fn the_default_survives_forgetting_a_session_called_default() {
        let d = daemon();
        d.set_auto_fresh_default(true).unwrap();
        assert!(!d.forget_session(&SessionId::from("default")).unwrap());
        assert!(d.auto_fresh_default());
    }

    #[tokio::test]
    async fn helpers_publish_the_locked_state() {
        let dir = tempfile::tempdir().unwrap();
        let d = daemon();
        let lead = fake_session(&d, dir.path(), "lock-lead", false);
        let helper = fake_session(&d, dir.path(), "lock-helper", true);
        let other = fake_session(&d, dir.path(), "lock-other", false);
        d.remember_helper(&lead, AgentKind::Claude, &helper);
        let all = d.summaries(false).unwrap();
        assert!(all.iter().find(|s| s.id == helper).unwrap().auto_fresh_locked);
        assert!(!all.iter().find(|s| s.id == other).unwrap().auto_fresh_locked);
        assert!(d.summary(&helper).unwrap().unwrap().auto_fresh_locked);
    }

    #[tokio::test]
    async fn cost_alone_never_auto_freshes_and_new_successor_waits_for_a_turn() {
        let dir = tempfile::tempdir().unwrap();
        let d = daemon();
        low_cost_threshold(&d, dir.path());
        let lead = fake_session(&d, dir.path(), "cost-lead", false);
        let id = fake_session(&d, dir.path(), "cost-helper", true);
        d.remember_helper(&lead, AgentKind::Claude, &id);
        // 59.5% of the window, but fully uncached: expensive, below the threshold.
        measured(&d, &id, 1, 119_000, 119_000);
        idle(&d, &id, false);
        d.assess_long_session(&id);
        let s = d.summary(&id).unwrap().unwrap();
        assert!(
            s.long_session
                .unwrap()
                .warning
                .unwrap()
                .contains("estimated at $")
        );
        assert!(
            d.fresh_with(&id, None, true, fake_open)
                .await
                .unwrap_err()
                .to_string()
                .contains("threshold")
        );
        assert!(d.terminals.queued(&id).is_empty());
        // A successor with no completed turn of its own is never eligible.
        let new = fake_session(&d, dir.path(), "cost-successor", true);
        d.set_auto_fresh(&new, true, None).unwrap();
        d.assess_long_session(&new);
        assert!(!d.entries().get(&new).is_some_and(|e| e.auto_ok));
        assert!(d.fresh_with(&new, None, true, fake_open).await.is_err());
    }

    #[tokio::test]
    async fn summaries_use_batched_auto_fresh_and_successor_lookups() {
        let dir = tempfile::tempdir().unwrap();
        let d = daemon();
        let a = fake_session(&d, dir.path(), "batch-a", false);
        let b = fake_session(&d, dir.path(), "batch-b", false);
        d.set_auto_fresh(&a, true, None).unwrap();
        let all = d.summaries(false).unwrap();
        assert!(all.iter().find(|s| s.id == a).unwrap().auto_fresh);
        assert!(!all.iter().find(|s| s.id == b).unwrap().auto_fresh);
        assert_eq!(
            d.lock()
                .store
                .meta_with_prefix("auto_fresh.")
                .unwrap()
                .len(),
            1
        );
        // The asker's successor link is followed from the one batched load.
        let c = fake_session(&d, dir.path(), "batch-c", false);
        d.set_fresh_successor(&b, &c).unwrap();
        ingest(
            &d,
            &a,
            vec![user("ask", &format!("agent:{b}")), ended("ok")],
        );
        let all = d.summaries(false).unwrap();
        assert_eq!(all.iter().find(|s| s.id == a).unwrap().helper_of, Some(c));
    }

    #[tokio::test]
    async fn prompt_recall_does_not_requeue_work_the_replacement_already_read() {
        let dir = tempfile::tempdir().unwrap();
        let d = daemon();
        let old = fake_session(&d, dir.path(), "held-old", true);
        measured(&d, &old, 1, 60_000, 0);
        idle(&d, &old, true);
        let rx = d.terminals.attach("held-old");
        d.send_app_prompt(&old, "keep me", "phone".into(), Some("p1".into()))
            .unwrap();
        let c = offer(&d, &old);
        let (new, ()) = tokio::join!(
            d.fresh_with(&old, Some(&c.id), false, fake_open),
            answer_handoff(&d, &old, rx)
        );
        let new = new.unwrap();
        take_first(&d, &new);
        assert!(d.replacement_ready(&old, &new).unwrap());
        assert!(d.entries().get(&old).unwrap().held.is_empty());
        assert!(
            d.lock()
                .store
                .prompt_dispatches(&old)
                .unwrap()
                .iter()
                .any(|claim| claim.route == "replacement"
                    && claim.prompt.id.as_deref() == Some("p1"))
        );
        // The replacement dies before the original is ended.
        let n = d.summary(&new).unwrap().unwrap();
        d.set_sharing(&NativeSessionRef::new(n.agent, n.native_id), false)
            .unwrap();
        let (stop, rx) = tokio::sync::watch::channel(false);
        let manager = tokio::spawn(run_with_open(d.clone(), rx, fake_open));
        tokio::time::timeout(Duration::from_secs(5), async {
            while d
                .summary(&old)
                .unwrap()
                .unwrap()
                .long_session
                .and_then(|state| state.error)
                .is_none()
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert!(d.terminals.queued(&old).is_empty());
        assert!(d.prompt_reviews(&old).unwrap().is_empty());
        assert!(matches!(
            d.recall_prompt(&old, "p1", "phone").unwrap(),
            crate::store::RecallResult::Handed
        ));
        let s = d.summary(&old).unwrap().unwrap();
        assert!(s.shared);
        let err = s.long_session.and_then(|l| l.error).unwrap_or_default();
        assert!(err.contains("closed before taking over"), "{err}");
        stop.send(true).unwrap();
        manager.await.unwrap();
    }

    #[tokio::test]
    async fn prompt_recall_replacement_claim_survives_restart_before_publication() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("fake.sqlite");
        let d = Daemon::open(Store::open(&db).unwrap(), vec![]).unwrap();
        let old = fake_session(&d, dir.path(), "claim-old", true);
        measured(&d, &old, 1, 60_000, 0);
        idle(&d, &old, true);
        let rx = d.terminals.attach("claim-old");
        d.send_app_prompt(
            &old,
            "leave this out",
            "phone".into(),
            Some("removed".into()),
        )
        .unwrap();
        d.send_app_prompt(
            &old,
            "carry this over",
            "phone".into(),
            Some("claimed".into()),
        )
        .unwrap();
        let cache = offer(&d, &old);
        assert!(matches!(
            d.recall_prompt(&old, "removed", "phone").unwrap(),
            crate::store::RecallResult::Recalled
        ));
        rusqlite::Connection::open(&db)
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER fail_pending BEFORE INSERT ON meta
             WHEN NEW.key LIKE 'fresh_pending.%'
             BEGIN SELECT RAISE(FAIL, 'lost replacement publication'); END;",
            )
            .unwrap();
        let (replacement, ()) = tokio::join!(
            d.fresh_with(&old, Some(&cache.id), false, fake_open),
            answer_handoff(&d, &old, rx)
        );
        assert!(format!("{:#}", replacement.unwrap_err()).contains("lost replacement publication"));
        assert!(matches!(
            d.recall_prompt(&old, "claimed", "phone").unwrap(),
            crate::store::RecallResult::Handed
        ));
        drop(d);

        let d = Daemon::open(Store::open(&db).unwrap(), vec![]).unwrap();
        let copy = d
            .lock()
            .store
            .queued_prompts()
            .unwrap()
            .into_iter()
            .find(|(session, _, prompt)| session != &old && prompt.text.contains("carry this over"))
            .expect("replacement persisted its first prompt");
        assert!(!copy.2.text.contains("leave this out"));
        assert!(
            !d.lock()
                .store
                .queued_prompts()
                .unwrap()
                .iter()
                .any(|(session, _, _)| session == &old)
        );
        assert!(matches!(
            d.recall_prompt(&old, "claimed", "phone").unwrap(),
            crate::store::RecallResult::Handed
        ));
        let reviews = d.prompt_reviews(&old).unwrap();
        assert_eq!(reviews.len(), 1);
        assert_eq!(reviews[0].prompt_ids, ["claimed"]);
        assert_eq!(reviews[0].text, "carry this over");
    }

    #[tokio::test]
    async fn failure_after_launch_ends_the_new_session_and_leaves_the_old_open() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("fake.sqlite");
        let d = Daemon::open(Store::open(&db).unwrap(), vec![]).unwrap();
        let old = fake_session(&d, dir.path(), "partial-old", true);
        measured(&d, &old, 1, 130_000, 0);
        idle(&d, &old, false);
        // Fail the crew move that follows a successful launch.
        rusqlite::Connection::open(&db)
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER fail_link BEFORE INSERT ON meta
                 WHEN NEW.key LIKE 'fresh_successor.%'
                 BEGIN SELECT RAISE(ABORT, 'injected'); END;",
            )
            .unwrap();
        let rx = d.terminals.attach("partial-old");
        let (result, ()) = tokio::join!(
            d.fresh_with(&old, None, false, fake_open),
            answer_handoff(&d, &old, rx)
        );
        assert!(result.is_err());
        let live: Vec<_> = d
            .summaries(false)
            .unwrap()
            .into_iter()
            .map(|s| s.id)
            .collect();
        assert_eq!(live, [old.clone()], "no second live session with the note");
        let s = d.summary(&old).unwrap().unwrap();
        assert!(s.shared && s.long_session.is_none_or(|l| l.replacement.is_none()));
    }

    #[test]
    fn one_million_context_variant_uses_the_large_window() {
        let c = Config::default();
        assert_eq!(c.window(Some("claude-opus-4-7[1m]")), Some(1_000_000));
        assert_eq!(c.window(Some("claude-opus-4-7")), Some(200_000));
        for model in [
            "claude-opus-5-5",
            "claude-sonnet-5-5",
            "claude-haiku-5-5",
            "claude-fable-5-2",
            "claude-mythos-5-2",
        ] {
            assert_eq!(c.window(Some(model)), Some(1_000_000), "{model}");
        }
        assert_eq!(c.window(Some("claude-haiku-4-5")), Some(200_000));
    }

    #[tokio::test]
    async fn transcript_accounting_and_config_changes() {
        let dir = tempfile::tempdir().unwrap();
        let d = daemon();
        d.reload_push(Some(dir.path())).unwrap();
        // The fixture was recorded on claude-opus-5-5; measure it against 200k
        // as when it was recorded (the default is now 1M).
        d.long_session_config(Some(("window:claude-opus-5-5".into(), "200000".into())))
            .unwrap();
        let id = fake_session(&d, dir.path(), "transcript", false);
        let path = dir.path().join("fake.jsonl");
        std::fs::write(
            &path,
            include_bytes!("../tests/fixtures/long-session-claude.jsonl"),
        )
        .unwrap();
        let mut update = update(&d, &id);
        update.transcript_path = Some(path);
        d.ingest(
            &update,
            EventSource::Hook,
            vec![user("Finish the review", "phone")],
        )
        .unwrap();
        d.refresh_tokens(&id);
        assert_eq!(notices(&d, &id), 0);
        idle(&d, &id, false);
        d.refresh_tokens(&id);
        assert_eq!(notices(&d, &id), 1);
        for (key, value) in [
            ("context-percent", "75"),
            ("cost-per-turn", "0.75"),
            ("claude-cache-minutes", "60"),
            ("codex-cache-minutes", "10"),
            ("window:claude-opus-5-5", "1000000"),
        ] {
            d.long_session_config(Some((key.into(), value.into())))
                .unwrap();
        }
        let config = d.long_config().unwrap();
        assert_eq!(config.context_percent, 75.);
        assert_eq!(config.cost_per_turn, 0.75);
        assert_eq!(config.cache_ms(AgentKind::Claude), Some(3_600_000));
        assert_eq!(config.cache_ms(AgentKind::Codex), Some(600_000));
        assert_eq!(config.window(Some("claude-opus-5-5")), Some(1_000_000));
        assert_eq!(config.window(Some("claude-sonnet")), Some(200_000));
        d.refresh_tokens(&id);
        assert!(d.summary(&id).unwrap().unwrap().long_session.is_none());
        assert!(
            d.long_session_config(Some(("cost-per-turn".into(), "-1".into())))
                .is_err()
        );
    }

    fn warning(d: &Daemon, id: &SessionId) -> Option<String> {
        d.summary(id)
            .unwrap()
            .unwrap()
            .long_session
            .and_then(|l| l.warning)
    }
    /// One finished turn of `n` tokens, then assess.
    fn turn(d: &Daemon, id: &SessionId, n: u64, input: u64) {
        static TURN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1000);
        let k = TURN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        ingest(d, id, vec![user("go", "phone")]);
        measured(d, id, k, n, input);
        idle(d, id, false);
        d.assess_long_session(id);
    }

    #[tokio::test]
    async fn dismissed_context_warning_waits_for_twenty_more_points() {
        let dir = tempfile::tempdir().unwrap();
        let d = daemon();
        let id = fake_session(&d, dir.path(), "dismiss", false);
        turn(&d, &id, 124_000, 0); // 62%
        assert!(warning(&d, &id).unwrap().contains("62%"));
        assert_eq!(notices(&d, &id), 1);
        d.dismiss_long_session(&id).unwrap();
        assert!(warning(&d, &id).is_none());
        assert!(d.entries().get(&id).is_some_and(|e| !e.auto_ok));
        turn(&d, &id, 150_000, 0); // 75%
        assert!(warning(&d, &id).is_none());
        turn(&d, &id, 163_000, 0); // 81.5%
        assert!(warning(&d, &id).is_none());
        // Dismissal survives a restart: entries are rebuilt from the store.
        d.entries().clear();
        turn(&d, &id, 164_000, 0); // 82% is not above 82
        assert!(warning(&d, &id).is_none());
        turn(&d, &id, 170_000, 0); // 85%
        assert!(warning(&d, &id).unwrap().contains("85%"));
        assert_eq!(notices(&d, &id), 2);
        // Dropping back under the base threshold (fresh/compaction) resets it.
        turn(&d, &id, 20_000, 0);
        assert!(warning(&d, &id).is_none());
        turn(&d, &id, 130_000, 0);
        assert!(warning(&d, &id).unwrap().contains("65%"));
    }

    #[tokio::test]
    async fn dismissed_cost_warning_stays_dismissed() {
        let dir = tempfile::tempdir().unwrap();
        let d = daemon();
        low_cost_threshold(&d, dir.path());
        let id = fake_session(&d, dir.path(), "dismiss-cost", false);
        turn(&d, &id, 110_000, 110_000); // $0.55, 55%
        assert!(warning(&d, &id).unwrap().contains("$0.55"));
        d.dismiss_long_session(&id).unwrap();
        d.entries().clear();
        turn(&d, &id, 112_000, 112_000);
        turn(&d, &id, 119_000, 119_000);
        assert!(warning(&d, &id).is_none());
        // Context is a separate measure and still warns once it is high enough.
        turn(&d, &id, 130_000, 130_000);
        let w = warning(&d, &id).unwrap();
        assert!(w.contains("65%") && !w.contains('$'), "{w}");
    }

    #[tokio::test]
    async fn dismiss_without_a_plain_warning_is_a_noop() {
        let dir = tempfile::tempdir().unwrap();
        let d = daemon();
        let id = fake_session(&d, dir.path(), "dismiss-none", false);
        d.dismiss_long_session(&id).unwrap();
        assert_eq!(d.dismissed(&id), Dismissed::default());
        assert!(d.dismiss_long_session(&SessionId::generate()).is_err());
    }

    #[tokio::test]
    async fn dismissed_session_does_not_auto_fresh_until_the_new_level() {
        let dir = tempfile::tempdir().unwrap();
        let d = daemon();
        let lead = fake_session(&d, dir.path(), "dismiss-lead", false);
        let id = fake_session(&d, dir.path(), "dismiss-helper", true);
        d.remember_helper(&lead, AgentKind::Claude, &id);
        turn(&d, &id, 124_000, 0); // 62%: eligible
        assert!(d.entries().get(&id).is_some_and(|e| e.auto_ok));
        d.dismiss_long_session(&id).unwrap();
        turn(&d, &id, 150_000, 0);
        assert!(d.entries().get(&id).is_some_and(|e| !e.auto_ok));
        assert!(
            d.fresh_with(&id, None, true, fake_open)
                .await
                .unwrap_err()
                .to_string()
                .contains("threshold")
        );
        turn(&d, &id, 170_000, 0);
        assert!(d.entries().get(&id).is_some_and(|e| e.auto_ok));
    }

    #[tokio::test]
    async fn tokens_beyond_the_window_mean_a_wrong_table_not_a_warning() {
        let dir = tempfile::tempdir().unwrap();
        let d = daemon();
        let lead = fake_session(&d, dir.path(), "over-lead", false);
        let id = fake_session(&d, dir.path(), "over-helper", true);
        d.remember_helper(&lead, AgentKind::Claude, &id);
        turn(&d, &id, 270_000, 0); // 135% of 200k
        assert!(warning(&d, &id).is_none());
        assert!(
            d.entries()
                .get(&id)
                .is_some_and(|e| !e.auto_ok && e.window_logged)
        );
        assert!(d.fresh_with(&id, None, true, fake_open).await.is_err());
        assert_eq!(notices(&d, &id), 0);
        // Cost is unaffected: the same session still warns about an expensive turn.
        turn(&d, &id, 420_000, 420_000); // $2.10 at the default $2.00
        let w = warning(&d, &id).unwrap();
        assert!(w.contains("$2.10") && !w.contains("context"), "{w}");
    }

    #[tokio::test]
    async fn a_turn_beyond_the_window_keeps_the_warning_and_does_not_notify_again() {
        let dir = tempfile::tempdir().unwrap();
        let d = daemon();
        let id = fake_session(&d, dir.path(), "flap", false);
        turn(&d, &id, 124_000, 0); // 62%: warns once
        assert!(warning(&d, &id).unwrap().contains("62%"));
        assert_eq!(notices(&d, &id), 1);
        turn(&d, &id, 210_000, 0); // 105%: the table is wrong, so this turn says nothing
        assert!(
            d.lock()
                .store
                .meta(&format!("long_warning.{id}"))
                .unwrap()
                .is_some()
        );
        turn(&d, &id, 190_000, 0); // 95%: still the same warning episode
        assert!(warning(&d, &id).unwrap().contains("95%"));
        assert_eq!(
            notices(&d, &id),
            1,
            "no second notice after a turn beyond the window"
        );
    }
}
