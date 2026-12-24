//! Each agent's budget, from every source Styrman can read without new secrets:
//! Karv's quota export, the rate-limit snapshots Codex writes into its session
//! logs, and the "usage limit reached … resets at" messages agents show (seen in
//! a session's events, or in Claude Code's transcripts). Never reads auth files.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use styr_core::budget::{
    AGENTS, AgentBudget, Budget, BudgetOut, BudgetWindow, Confidence, limit_hit, parse_rfc3339_utc,
    window_kind,
};
use styr_core::phone::UsageProvider;

const TAIL_BYTES: u64 = 256 * 1024;
const STATE_FILE: &str = "budget.json";
const WEEK_MS: i64 = 7 * 86_400_000;

/// Limit messages Styrman saw in sessions: kept on disk, so a restart remembers.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Seen {
    #[serde(default)]
    pub agents: BTreeMap<String, BudgetOut>,
    #[serde(default)]
    pub sessions: BTreeMap<String, BudgetOut>,
    #[serde(default)]
    succeeded: BTreeMap<String, i64>,
    #[serde(default)]
    probe_ok: BTreeMap<String, i64>,
    #[serde(default)]
    probes: BTreeMap<String, i64>,
    #[serde(default)]
    probe_unknown: BTreeMap<String, i64>,
    #[serde(default)]
    session_agents: BTreeMap<String, String>,
}

impl Seen {
    pub fn load(dir: &Path) -> Self {
        std::fs::read(dir.join(STATE_FILE))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, dir: &Path) -> anyhow::Result<()> {
        let tmp = dir.join(format!("{STATE_FILE}.tmp"));
        std::fs::write(&tmp, serde_json::to_vec_pretty(self)?)?;
        std::fs::rename(tmp, dir.join(STATE_FILE))?;
        Ok(())
    }

    /// Record a session hitting its limit. False when it was already marked
    /// out for this stretch (so the push goes once).
    pub fn mark(&mut self, session: &str, agent: &str, out: BudgetOut) -> bool {
        let now = out.seen_at_ms;
        let fresh = self.sessions.get(session).is_none_or(|o| !o.active(now));
        self.sessions.insert(session.into(), out.clone());
        self.session_agents.insert(session.into(), agent.into());
        let a = self
            .agents
            .entry(agent.into())
            .or_insert_with(|| out.clone());
        if a.seen_at_ms <= out.seen_at_ms {
            *a = out;
        }
        // Old entries go.
        self.sessions.retain(|_, o| now - o.seen_at_ms < WEEK_MS);
        self.session_agents
            .retain(|id, _| self.sessions.contains_key(id));
        fresh
    }

    /// The agent worked again: the session's mark goes. True when there was one.
    pub fn clear_session(&mut self, session: &str) -> bool {
        self.session_agents.remove(session);
        self.sessions.remove(session).is_some()
    }

    fn success(&mut self, agent: &str, at: i64) -> bool {
        // An earlier reply can arrive late, and must not undo a subsequent limit.
        let prior = self.succeeded.entry(agent.into()).or_default();
        if *prior >= at {
            return false;
        }
        *prior = at;
        self.sessions.retain(|id, out| {
            !(self
                .session_agents
                .get(id)
                .is_some_and(|name| name == agent)
                && out.until_ms.is_none()
                && out.seen_at_ms < at)
        });
        self.session_agents
            .retain(|id, _| self.sessions.contains_key(id));
        true
    }

    /// The session's mark, while it lasts.
    pub fn session_out(&self, session: &str, now: i64) -> Option<&BudgetOut> {
        self.sessions.get(session).filter(|o| o.active(now))
    }
}

/// Styrman's agent name for a Karv provider id.
fn karv_agent(id: &str) -> Option<&'static str> {
    match id {
        "claude" => Some("claude"),
        "codex" => Some("codex"),
        "gemini" | "agy" | "antigravity" => Some("agy"),
        _ => None,
    }
}

/// Local time minus UTC, in seconds, at `ms`.
pub fn local_offset(ms: i64) -> i64 {
    let t = (ms / 1000) as libc::time_t;
    let mut tm = std::mem::MaybeUninit::<libc::tm>::uninit();
    // SAFETY: localtime_r fills tm on success; we read it only then.
    unsafe {
        if libc::localtime_r(&t, tm.as_mut_ptr()).is_null() {
            return 0;
        }
        tm.assume_init().tm_gmtoff
    }
}

/// Everything known, per agent (claude, codex, agy), in that order.
pub fn assemble(
    karv: &[UsageProvider],
    codex: Option<Vec<BudgetWindow>>,
    claude_log: Option<BudgetOut>,
    seen: &Seen,
    now: i64,
) -> Budget {
    let mut agents: Vec<AgentBudget> = AGENTS.iter().map(|a| AgentBudget::new(a)).collect();
    let get = |agents: &mut Vec<AgentBudget>, name: &str| -> usize {
        agents.iter().position(|a| a.agent == name).unwrap_or(0)
    };
    for p in crate::usage::filter_windows(karv.to_vec(), codex.as_deref(), now) {
        let Some(name) = karv_agent(&p.id) else {
            continue;
        };
        let i = get(&mut agents, name);
        for w in &p.windows {
            let kind = window_kind(w.window_seconds, &w.title);
            agents[i].add(BudgetWindow {
                kind,
                used_fraction: w.used_fraction,
                resets_at_ms: (w.resets_at_ms > 0).then_some(w.resets_at_ms),
                source: "karv".into(),
                observed_at_ms: p.observed_at_ms,
                confidence: if p.estimated {
                    Confidence::Low
                } else {
                    Confidence::Medium
                },
            });
        }
    }
    if let Some(ws) = codex {
        let i = get(&mut agents, "codex");
        for w in ws {
            agents[i].add(w);
        }
    }
    if let Some(o) = claude_log {
        let i = get(&mut agents, "claude");
        agents[i].saw_out(o);
    }
    for (name, o) in &seen.agents {
        if let Some(a) = agents.iter_mut().find(|a| &a.agent == name) {
            a.saw_out(o.clone());
        }
    }
    for a in &mut agents {
        a.probe_ok_ms = seen.probe_ok.get(&a.agent).copied();
        let recovered = a.out.as_ref().and_then(|out| {
            seen.succeeded
                .get(&a.agent)
                .copied()
                .filter(|at| *at > out.seen_at_ms && out.until_ms.is_none_or(|reset| *at >= reset))
        });
        if recovered.is_some() || a.out.as_ref().is_some_and(|o| !o.active(now)) {
            a.out = None;
        }
        for w in &mut a.windows {
            *w = w.at(now);
            // A successful post-reset run supersedes a meter that still says out.
            if let Some(at) = recovered
                && w.source == "karv"
                && w.observed_at_ms <= at
                && w.used_fraction >= 1.0
            {
                *w = BudgetWindow {
                    used_fraction: 0.0,
                    source: "assumed".into(),
                    observed_at_ms: at,
                    confidence: Confidence::Low,
                    ..w.clone()
                };
            }
        }
    }
    Budget { at_ms: now, agents }
}

/// The last `TAIL_BYTES` of a file, from a line start.
fn tail(path: &Path) -> Option<String> {
    let mut f = std::fs::File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    let from = len.saturating_sub(TAIL_BYTES);
    f.seek(SeekFrom::Start(from)).ok()?;
    let mut buf = Vec::new();
    f.read_to_end(&mut buf).ok()?;
    let s = String::from_utf8_lossy(&buf).into_owned();
    Some(if from > 0 {
        s.split_once('\n')
            .map(|(_, r)| r.to_owned())
            .unwrap_or_default()
    } else {
        s
    })
}

/// The newest files (by mtime) among `dirs`' files matching `keep`.
fn newest(dirs: &[PathBuf], keep: impl Fn(&Path) -> bool, n: usize) -> Vec<PathBuf> {
    let mut files: Vec<(std::time::SystemTime, PathBuf)> = dirs
        .iter()
        .filter_map(|d| std::fs::read_dir(d).ok())
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| keep(p))
        .filter_map(|p| Some((p.metadata().ok()?.modified().ok()?, p)))
        .collect();
    files.sort_by(|a, b| b.0.cmp(&a.0));
    files.into_iter().take(n).map(|(_, p)| p).collect()
}

/// Subdirectories, highest name first (Codex's yyyy/mm/dd).
fn subdirs_desc(dir: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    v.sort();
    v.reverse();
    v
}

/// Codex's latest rate-limit snapshot from its session logs
/// (`$CODEX_HOME/sessions/yyyy/mm/dd/rollout-*.jsonl`, `rate_limits` on token counts).
pub fn codex_windows(codex_home: &Path) -> Option<Vec<BudgetWindow>> {
    let sessions = codex_home.join("sessions");
    // The two newest day folders are plenty: the snapshot is in the newest log.
    let mut days = Vec::new();
    'outer: for y in subdirs_desc(&sessions) {
        for m in subdirs_desc(&y) {
            for d in subdirs_desc(&m) {
                days.push(d);
                if days.len() == 2 {
                    break 'outer;
                }
            }
        }
    }
    let logs = newest(
        &days,
        |p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("rollout-") && n.ends_with(".jsonl"))
        },
        5,
    );
    let mut best: Option<(i64, Vec<BudgetWindow>)> = None;
    for log in logs {
        let Some(text) = tail(&log) else { continue };
        let Some((at, ws)) = text
            .lines()
            .rev()
            .filter(|l| l.contains("\"rate_limits\""))
            .find_map(codex_line)
        else {
            continue;
        };
        if best.as_ref().is_none_or(|(b, _)| at > *b) {
            best = Some((at, ws));
        }
    }
    best.map(|(_, ws)| ws)
}

/// One rollout line with `payload.rate_limits.{primary,secondary}`.
fn codex_line(line: &str) -> Option<(i64, Vec<BudgetWindow>)> {
    let v: serde_json::Value = serde_json::from_str(line).ok()?;
    let at = parse_rfc3339_utc(v["timestamp"].as_str()?)?;
    let rl = &v["payload"]["rate_limits"];
    let ws: Vec<BudgetWindow> = ["primary", "secondary"]
        .iter()
        .filter_map(|k| {
            let w = &rl[k];
            let used = w["used_percent"].as_f64()? / 100.0;
            let minutes = w["window_minutes"].as_f64();
            let resets = w["resets_at"]
                .as_i64()
                .map(|s| s * 1000)
                .or_else(|| w["resets_in_seconds"].as_i64().map(|s| at + s * 1000));
            Some(BudgetWindow {
                kind: window_kind(Some(minutes? * 60.0), k),
                used_fraction: used.clamp(0.0, 1.0),
                resets_at_ms: resets,
                source: "agent log".into(),
                observed_at_ms: at,
                confidence: Confidence::High,
            })
        })
        .collect();
    // A partially parsed snapshot isn't evidence that a window is absent.
    let reported = ["primary", "secondary"]
        .iter()
        .filter(|k| !rl[*k].is_null())
        .count();
    (!ws.is_empty() && ws.len() == reported).then_some((at, ws))
}

/// The latest limit message in Claude Code's recent transcripts
/// (`~/.claude/projects/*/*.jsonl`, the last week, newest few).
pub fn claude_log_out(claude_home: &Path) -> Option<BudgetOut> {
    let projects = subdirs_desc(&claude_home.join("projects"));
    let week_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(7 * 86_400);
    let logs = newest(
        &projects,
        |p| {
            p.extension().is_some_and(|e| e == "jsonl")
                && p.metadata()
                    .and_then(|m| m.modified())
                    .is_ok_and(|t| t > week_ago)
        },
        30,
    );
    let mut best: Option<BudgetOut> = None;
    for log in logs {
        let Some(text) = tail(&log) else { continue };
        for line in text.lines().rev() {
            if !line.contains("limit") {
                continue;
            }
            if let Some(o) = claude_line(line)
                && best.as_ref().is_none_or(|b| o.seen_at_ms > b.seen_at_ms)
            {
                best = Some(o);
                break;
            }
        }
    }
    best
}

/// A transcript line that is Claude Code's own limit message (an API error it
/// wrote as an assistant message), not the model talking about limits.
fn claude_line(line: &str) -> Option<BudgetOut> {
    let v: serde_json::Value = serde_json::from_str(line).ok()?;
    if v["type"] != "assistant" || v["isApiErrorMessage"] != true && v["error"].is_null() {
        return None;
    }
    let at = parse_rfc3339_utc(v["timestamp"].as_str()?)?;
    let content = &v["message"]["content"];
    let text = content.as_str().map(str::to_owned).or_else(|| {
        content.as_array().map(|a| {
            a.iter()
                .filter_map(|c| c["text"].as_str())
                .collect::<Vec<_>>()
                .join("\n")
        })
    })?;
    let hit = limit_hit(&text, at, local_offset(at))?;
    Some(BudgetOut {
        until_ms: hit.until_ms,
        seen_at_ms: at,
        message: one_line(&text),
        source: "claude-log".into(),
    })
}

pub fn one_line(s: &str) -> String {
    let l = s
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    crate::push::shorten(l, 160)
}

#[cfg(not(test))]
fn home() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}

#[cfg(not(test))]
pub(crate) fn local_codex_windows() -> Option<Vec<BudgetWindow>> {
    std::env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .or_else(|| home().map(|h| h.join(".codex")))
        .as_deref()
        .and_then(codex_windows)
}

/// Read every source now.
#[cfg(not(test))]
pub fn read(seen: &Seen, now: i64) -> Budget {
    let codex = local_codex_windows();
    let claude_home = std::env::var_os("CLAUDE_CONFIG_DIR")
        .map(PathBuf::from)
        .or_else(|| home().map(|h| h.join(".claude")));
    assemble(
        &crate::usage::read_raw(),
        codex,
        claude_home.as_deref().and_then(claude_log_out),
        seen,
        now,
    )
}

/// In memory: the marks (loaded once) and sessions whose push is still due.
#[derive(Default)]
pub struct BudgetMem {
    seen: Option<Seen>,
    unpushed: std::collections::HashSet<styr_core::ids::SessionId>,
    #[cfg(test)]
    probe: Option<std::sync::Arc<crate::usage_probe::Probe>>,
    #[cfg(test)]
    pub(crate) fixture: Option<Budget>,
}

/// "15:00" today, else "Sat 09:00" (local time).
pub fn clock(ms: i64, now: i64) -> String {
    let t = (ms / 1000) as libc::time_t;
    let mut tm = std::mem::MaybeUninit::<libc::tm>::uninit();
    let mut out = [0u8; 32];
    let fmt = if (ms - now).abs() < 20 * 3_600_000 {
        c"%H:%M"
    } else {
        c"%a %H:%M"
    };
    // SAFETY: localtime_r fills tm on success; strftime writes into out.
    let len = unsafe {
        if libc::localtime_r(&t, tm.as_mut_ptr()).is_null() {
            return "?".into();
        }
        libc::strftime(
            out.as_mut_ptr().cast(),
            out.len(),
            fmt.as_ptr(),
            tm.as_ptr(),
        )
    };
    String::from_utf8_lossy(&out[..len]).into_owned()
}

impl crate::daemon::Daemon {
    fn budget_mem(&self) -> std::sync::MutexGuard<'_, BudgetMem> {
        let mut g = self.budget.lock().unwrap_or_else(|p| p.into_inner());
        if g.seen.is_none() {
            g.seen = Some(
                self.data_dir_path()
                    .map(|d| Seen::load(&d))
                    .unwrap_or_default(),
            );
        }
        g
    }

    /// Limit messages seen in sessions (budget.json in the data folder).
    pub(crate) fn budget_seen(&self) -> Seen {
        let g = self.budget_mem();
        let s = g.seen.as_ref().expect("loaded");
        s.clone()
    }

    /// The session is out of budget now: until when, from what message.
    pub fn session_out(&self, session: &styr_core::ids::SessionId) -> Option<BudgetOut> {
        let now = styr_core::event::now_ms();
        self.budget_mem()
            .seen
            .as_ref()
            .and_then(|s| s.session_out(session.as_str(), now).cloned())
    }

    /// An event of a shared session: if it is the agent saying it hit its limit,
    /// mark the session (once per stretch, a push due); if it is a reply, the agent
    /// works again and the mark goes. True when the mark changed.
    pub(crate) fn budget_event(
        &self,
        session: &styr_core::ids::SessionId,
        agent: styr_core::ids::AgentKind,
        kind: &styr_core::event::EventKind,
        at: i64,
    ) -> bool {
        use styr_core::event::{EventKind, TextMode};
        let reply = matches!(
            kind,
            EventKind::AssistantMessage {
                mode: TextMode::Final,
                ..
            }
        );
        let text = styr_core::budget::limit_text(kind);
        if text.is_none() && !reply {
            return false;
        }
        let text = text.unwrap_or_default();
        let hit = (!text.is_empty())
            .then(|| limit_hit(text, at, local_offset(at)))
            .flatten();
        let mut g = self.budget_mem();
        let mem = &mut *g;
        let seen = mem.seen.as_mut().expect("loaded");
        let mut persist = false;
        let changed = match hit {
            Some(hit) => {
                persist = true;
                let fresh = seen.mark(
                    session.as_str(),
                    agent_name(agent),
                    BudgetOut {
                        until_ms: hit.until_ms,
                        seen_at_ms: at,
                        message: one_line(text),
                        source: "session".into(),
                    },
                );
                if fresh {
                    mem.unpushed.insert(session.clone());
                }
                fresh
            }
            None if reply => {
                let cleared = seen.clear_session(session.as_str());
                persist = seen.success(agent_name(agent), at);
                cleared
            }
            None => false,
        };
        if (changed || persist)
            && let Some(dir) = self.data_dir_path()
            && let Err(error) = seen.save(&dir)
        {
            tracing::warn!(%error, "couldn't save budget.json");
        }
        changed
    }

    /// Whether the session just ran out and its push is due; true once.
    pub(crate) fn take_budget_push(&self, session: &styr_core::ids::SessionId) -> bool {
        self.budget_mem().unpushed.remove(session)
    }

    /// The push for a session that ran out: "Out of budget until 15:00. Continue
    /// with Codex?" (reads the budget: blocking).
    pub(crate) fn budget_notification(
        &self,
        session: &styr_core::ids::SessionId,
    ) -> Option<crate::push::Notification> {
        let out = self.session_out(session)?;
        let s = self.summary(session).ok().flatten()?;
        let now = styr_core::event::now_ms();
        let me = agent_name(s.agent);
        let repo = s
            .cwd
            .as_ref()
            .and_then(|p| p.file_name())
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "session".into());
        let until = match out.until_ms {
            Some(t) => format!("Out of budget until {}.", clock(t, now)),
            None => "Out of budget (it didn't say until when).".into(),
        };
        let others = self.handoff_candidates(Some(me));
        let others: Vec<&str> = others.iter().map(String::as_str).collect();
        let next = styr_core::budget::pick(&self.budget(), &others, now)
            .map(|(a, _)| format!(" Continue with {}?", display_name(&a)))
            .unwrap_or_default();
        Some(crate::push::Notification {
            title: format!("{} · {repo}", display_name(me)),
            body: format!("{until}{next}"),
            session: Some(session.clone()),
            category: Some("BUDGET"),
            collapse_id: Some(format!("budget-{session}")),
            request: None,
        })
    }

    /// Agents a handoff can go to: installed and verified, other than `except`.
    pub fn handoff_candidates(&self, except: Option<&str>) -> Vec<String> {
        self.agent_versions()
            .into_iter()
            .filter(|v| v.verified && v.agent != styr_core::ids::AgentKind::Pty)
            .map(|v| agent_name(v.agent).to_owned())
            .filter(|a| Some(a.as_str()) != except)
            .collect()
    }

    pub(crate) fn reserve_reason(
        &self,
        agent: styr_core::ids::AgentKind,
        b: &Budget,
    ) -> Option<String> {
        // The Claude weekly threshold, and the keep-free rule for Claude and Codex.
        let name = agent_name(agent);
        self.usage_settings()
            .reserve_reason_at(b.agents.iter().find(|a| a.agent == name)?, b.at_ms)
    }

    pub(crate) fn probe_if_unsure(&self, reading: &AgentBudget, now: i64) -> bool {
        if reading
            .out
            .as_ref()
            .is_some_and(|out| out.until_ms.is_some())
            || !(reading.verified || reading.installed)
        {
            return false;
        }
        if reading.out.is_none()
            && !reading.windows.is_empty()
            && !reading.windows.iter().any(|w| w.uncertain(now))
        {
            return false;
        }
        let Ok(agent) = reading.agent.parse() else {
            return false;
        };
        #[cfg(not(test))]
        if crate::usage_probe::disabled(self.data_dir_path().as_deref()) {
            return false;
        }
        #[cfg(not(test))]
        let probe: &crate::usage_probe::Probe = &crate::usage_probe::run;
        #[cfg(test)]
        let Some(fake) = self.budget_mem().probe.clone() else {
            return false;
        };
        #[cfg(test)]
        let probe: &crate::usage_probe::Probe = fake.as_ref();
        self.check_usage(agent, now, probe)
    }

    fn check_usage(
        &self,
        agent: styr_core::ids::AgentKind,
        now: i64,
        probe: &crate::usage_probe::Probe,
    ) -> bool {
        let name = agent_name(agent);
        {
            let mut g = self.budget_mem();
            let seen = g.seen.as_mut().expect("loaded");
            if seen.probes.get(name).is_some_and(|at| {
                let interval = if seen.probe_unknown.get(name) == Some(at) {
                    crate::usage_probe::RETRY_MS
                } else {
                    crate::usage_probe::INTERVAL_MS
                };
                now.saturating_sub(*at) < interval
            }) {
                return false;
            }
            seen.probes.insert(name.into(), now);
            seen.probe_unknown.remove(name);
            self.save_budget_seen(seen);
        }
        let result = probe(agent, now);
        let mut g = self.budget_mem();
        let seen = g.seen.as_mut().expect("loaded");
        match result {
            crate::usage_probe::Result::Available => {
                seen.probe_ok.insert(name.into(), now);
                seen.success(name, now);
            }
            crate::usage_probe::Result::Limited(out) => {
                if seen
                    .agents
                    .get(name)
                    .is_none_or(|o| o.seen_at_ms <= out.seen_at_ms)
                {
                    seen.agents.insert(name.into(), out);
                }
            }
            crate::usage_probe::Result::Unknown => {
                if seen.probes.get(name) == Some(&now) {
                    seen.probe_unknown.insert(name.into(), now);
                    self.save_budget_seen(seen);
                }
                return false;
            }
        }
        self.save_budget_seen(seen);
        true
    }

    fn save_budget_seen(&self, seen: &Seen) {
        if let Some(dir) = self.data_dir_path()
            && let Err(error) = seen.save(&dir)
        {
            tracing::warn!(%error, "couldn't save budget.json");
        }
    }

    pub(crate) fn budget_for_start(&self, agent: styr_core::ids::AgentKind, probe: bool) -> Budget {
        let mut b = self.budget();
        if probe
            && b.agents
                .iter()
                .find(|a| a.agent == agent_name(agent))
                .is_some_and(|a| self.probe_if_unsure(a, b.at_ms))
        {
            b = self.budget();
        }
        b
    }

    /// Each agent's budget now, with whether it's installed and verified.
    pub fn budget(&self) -> Budget {
        #[cfg(test)]
        if let Some(b) = self.budget_mem().fixture.clone() {
            return b;
        }
        let now = styr_core::event::now_ms();
        #[cfg(not(test))]
        let mut b = if crate::usage_probe::isolated(self.data_dir_path().as_deref()) {
            assemble(&[], None, None, &self.budget_seen(), now)
        } else {
            read(&self.budget_seen(), now)
        };
        #[cfg(test)]
        let mut b = assemble(&[], None, None, &self.budget_seen(), now);
        for v in self.agent_versions() {
            let name = agent_name(v.agent);
            if let Some(a) = b.agents.iter_mut().find(|a| a.agent == name) {
                a.installed = true;
                a.verified = v.verified;
            }
        }
        b
    }
}

/// "Claude", "Codex", "agy".
pub fn display_name(agent: &str) -> &str {
    match agent {
        "claude" => "Claude",
        "codex" => "Codex",
        other => other,
    }
}

/// Styrman's short name for an agent ("agy", not "antigravity").
pub fn agent_name(a: styr_core::ids::AgentKind) -> &'static str {
    match a {
        styr_core::ids::AgentKind::Antigravity => "agy",
        other => other.as_str(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LINE: &str = include_str!("../tests/fixtures/codex-rate-limits-dual.jsonl");

    #[test]
    fn reads_codexs_newest_rate_limits() {
        let home = tempfile::tempdir().unwrap();
        let day = home.path().join("sessions/2026/12/08");
        std::fs::create_dir_all(&day).unwrap();
        let older = LINE.replace("94.0", "50.0").replace("22:11", "21:11");
        std::fs::write(
            day.join("rollout-a.jsonl"),
            format!(
                "{{\"type\":\"session_meta\"}}\n{older}\n{LINE}\n{{\"type\":\"response_item\"}}\n"
            ),
        )
        .unwrap();
        std::fs::write(day.join("notes.txt"), "x").unwrap();
        let ws = codex_windows(home.path()).unwrap();
        assert_eq!(ws.len(), 2);
        assert_eq!((ws[0].kind.as_str(), ws[0].used_fraction), ("5h", 0.13));
        assert_eq!((ws[1].kind.as_str(), ws[1].used_fraction), ("weekly", 0.94));
        assert_eq!(ws[1].resets_at_ms, Some(1_796_889_184_000));
        assert_eq!(ws[0].source, "agent log");
        assert!(codex_windows(&home.path().join("none")).is_none());
    }

    #[test]
    fn weekly_only_codex_suppresses_karv_short_window() {
        let line = include_str!("../tests/fixtures/codex-rate-limits-weekly.jsonl");
        let (now, _) = codex_line(line).unwrap();
        let home = tempfile::tempdir().unwrap();
        let day = home.path().join("sessions/2026/12/08");
        std::fs::create_dir_all(&day).unwrap();
        std::fs::write(day.join("rollout-a.jsonl"), format!("{LINE}{line}")).unwrap();
        let windows = codex_windows(home.path()).unwrap();
        assert_eq!(windows.len(), 1);
        assert_eq!(
            (windows[0].kind.as_str(), windows[0].used_fraction),
            ("weekly", 0.01)
        );
        let provider = |reset| {
            serde_json::from_value::<UsageProvider>(serde_json::json!({
            "id":"codex", "estimated":false, "observed_at_ms":now,
            "windows":[{"title":"5h Window","used_fraction":1.0,"resets_at_ms":reset,"rolling":false}]
        })).unwrap()
        };
        let plausible = provider(now + 3_600_000);
        let invalid = provider(now + WEEK_MS);
        let reading = |p, log, at| {
            assemble(&[p], log, None, &Seen::default(), at)
                .agents
                .remove(1)
        };
        // The raw provider payload sent to the app and used by the pipeline
        // must agree with the consolidated routing budget.
        assert!(
            crate::usage::filter_windows(vec![plausible.clone()], Some(&windows), now).is_empty()
        );
        assert!(crate::usage::filter_windows(vec![invalid.clone()], None, now).is_empty());
        let (_, dual) = codex_line(LINE).unwrap();
        assert_eq!(
            crate::usage::filter_windows(vec![plausible.clone()], Some(&dual), now).len(),
            1
        );
        let a = reading(plausible.clone(), Some(windows.clone()), now);
        assert_eq!(a.windows.len(), 1);
        assert_eq!(a.room(now), Some(0.99));
        assert_eq!(reading(invalid, None, now).room(now), None);
        assert_eq!(reading(plausible.clone(), None, now).room(now), Some(0.0));
        assert_eq!(
            reading(plausible, Some(windows), now + 7_200_001)
                .windows
                .len(),
            2
        );
    }

    #[test]
    fn reads_claudes_limit_message_but_not_talk_about_limits() {
        let home = tempfile::tempdir().unwrap();
        let proj = home.path().join("projects/-x");
        std::fs::create_dir_all(&proj).unwrap();
        let api = r#"{"type":"assistant","isApiErrorMessage":true,"timestamp":"2026-12-09T09:00:00Z","message":{"content":[{"type":"text","text":"Claude AI usage limit reached|1796900000"}]}}"#;
        let talk = r#"{"type":"assistant","timestamp":"2026-12-09T10:00:00Z","message":{"content":[{"type":"text","text":"I added a usage limit reached check."}]}}"#;
        std::fs::write(proj.join("s.jsonl"), format!("{api}\n{talk}\n")).unwrap();
        let o = claude_log_out(home.path()).unwrap();
        assert_eq!(o.until_ms, Some(1_796_900_000_000));
        assert_eq!(o.source, "claude-log");
    }

    #[test]
    fn assembles_every_source_per_agent() {
        let karv: Vec<UsageProvider> = serde_json::from_value(serde_json::json!([
            {"id":"gemini","estimated":false,"observed_at_ms":1000,
             "windows":[{"title":"Daily","used_fraction":0.2,"resets_at_ms":5000,"rolling":false}]},
            {"id":"codex","estimated":false,"observed_at_ms":1000,
             "windows":[{"title":"Weekly","used_fraction":0.5,"resets_at_ms":9_000_000_000_000_i64,
               "rolling":false,"window_seconds":604800.0}]}
        ]))
        .unwrap();
        let (_, codex) = codex_line(LINE).unwrap();
        let mut seen = Seen::default();
        let now = 1_796_700_000_000;
        assert!(seen.mark(
            "S1",
            "claude",
            BudgetOut {
                until_ms: Some(now + 3_600_000),
                seen_at_ms: now,
                message: "limit".into(),
                source: "session".into()
            }
        ));
        assert!(
            !seen.mark(
                "S1",
                "claude",
                BudgetOut {
                    until_ms: Some(now + 3_600_000),
                    seen_at_ms: now + 1,
                    message: "limit".into(),
                    source: "session".into()
                }
            ),
            "marked once per stretch"
        );
        let b = assemble(&karv, Some(codex), None, &seen, now);
        let names: Vec<&str> = b.agents.iter().map(|a| a.agent.as_str()).collect();
        assert_eq!(names, ["claude", "codex", "agy"]);
        assert_eq!(b.agents[0].room(now), Some(0.0), "claude out");
        let codex = &b.agents[1];
        let weekly = codex.windows.iter().find(|w| w.kind == "weekly").unwrap();
        assert_eq!(weekly.source, "agent log", "fresher than Karv's");
        assert_eq!(b.agents[2].windows[0].kind, "Daily");
        // Saved and loaded.
        let dir = tempfile::tempdir().unwrap();
        seen.save(dir.path()).unwrap();
        assert!(Seen::load(dir.path()).session_out("S1", now).is_some());
        assert!(
            Seen::load(dir.path())
                .session_out("S1", now + 7_200_000)
                .is_none()
        );
    }

    #[test]
    fn fake_probe_runs_once_per_agent_per_half_hour() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        let d =
            crate::Daemon::open(crate::store::Store::open_in_memory().unwrap(), vec![]).unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let n = calls.clone();
        d.budget_mem().probe = Some(Arc::new(move |_, _| {
            n.fetch_add(1, Ordering::SeqCst);
            crate::usage_probe::Result::Available
        }));
        let mut reading = AgentBudget::new("agy");
        reading.verified = true;
        let now = 100_000_000;
        assert!(d.probe_if_unsure(&reading, now));
        assert!(!d.probe_if_unsure(&reading, now + 29 * 60_000));
        assert!(d.probe_if_unsure(&reading, now + 30 * 60_000));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(d.budget_seen().probe_ok["agy"], now + 30 * 60_000);
    }

    #[test]
    fn unknown_reset_clears_on_reply_or_probe_and_unknown_probe_retries() {
        use crate::usage_probe::Result;
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        let d =
            crate::Daemon::open(crate::store::Store::open_in_memory().unwrap(), vec![]).unwrap();
        let now = 100_000_000;
        let mark = BudgetOut {
            until_ms: None,
            seen_at_ms: now,
            message: "quota reached".into(),
            source: "session".into(),
        };
        let mut seen = Seen::default();
        seen.mark("s", "agy", mark.clone());
        seen.success("agy", now - 1);
        assert!(
            assemble(&[], None, None, &seen, now).agents[2]
                .out
                .is_some()
        );
        seen.success("agy", now + 1);
        assert!(
            assemble(&[], None, None, &seen, now + 1).agents[2]
                .out
                .is_none()
        );
        assert!(seen.session_out("s", now + 1).is_none());

        seen.mark(
            "s",
            "agy",
            BudgetOut {
                seen_at_ms: now + 2,
                ..mark
            },
        );
        let mut reading = assemble(&[], None, None, &seen, now + 2).agents.remove(2);
        reading.verified = true;
        let calls = Arc::new(AtomicUsize::new(0));
        let n = calls.clone();
        {
            let mut mem = d.budget_mem();
            mem.seen = Some(seen);
            mem.probe = Some(Arc::new(move |_, _| {
                if n.fetch_add(1, Ordering::SeqCst) == 0 {
                    Result::Unknown
                } else {
                    Result::Available
                }
            }));
        }
        let start = now + 3;
        assert!(!d.probe_if_unsure(&reading, start));
        assert!(!d.probe_if_unsure(&reading, start + 299_999));
        assert!(d.probe_if_unsure(&reading, start + 300_000));
        assert!(!d.probe_if_unsure(&reading, start + 600_000));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        let seen = d.budget_seen();
        assert!(
            assemble(&[], None, None, &seen, start + 300_000).agents[2]
                .out
                .is_none()
        );
        assert!(seen.session_out("s", start + 300_000).is_none());
    }

    #[test]
    fn expired_reading_becomes_assumed_until_newer_window() {
        let (_, windows) = codex_line(LINE).unwrap();
        let reset = windows[1].resets_at_ms.unwrap();
        let mut newer = windows[1].clone();
        let budget = assemble(&[], Some(windows), None, &Seen::default(), reset);
        let weekly = &budget.agents[1].windows[1];
        assert_eq!(
            (weekly.source.as_str(), weekly.used_fraction),
            ("assumed", 0.0)
        );
        assert_eq!(weekly.observed_at_ms, reset);
        assert!(weekly.uncertain(reset));
        newer.observed_at_ms = reset + 1;
        newer.resets_at_ms = Some(reset + WEEK_MS);
        let budget = assemble(&[], Some(vec![newer]), None, &Seen::default(), reset + 1);
        assert_eq!(budget.agents[1].windows[0].used_fraction, 0.94);
    }

    #[test]
    fn agent_quota_and_post_reset_success_outrank_karv() {
        let at = 100_000;
        let hit = limit_hit("HTTP 429: Individual quota reached. Resets in 64h", at, 0).unwrap();
        let reset = at + 64 * 3_600_000;
        assert_eq!(hit.until_ms, Some(reset));
        let provider = |fraction| {
            serde_json::from_value(serde_json::json!({
                "id": "gemini", "estimated": false, "observed_at_ms": at + 1,
                "windows": [{"title": "Weekly", "used_fraction": fraction,
                             "resets_at_ms": reset + WEEK_MS, "rolling": false}]
            }))
            .unwrap()
        };
        let mut seen = Seen::default();
        seen.mark(
            "agy-session",
            "agy",
            BudgetOut {
                until_ms: hit.until_ms,
                seen_at_ms: at,
                message: "Individual quota reached".into(),
                source: "agent error".into(),
            },
        );
        seen.success("agy", reset - 1);
        let b = assemble(&[provider(0.30)], None, None, &seen, reset - 1);
        assert_eq!(b.agents[2].room(reset - 1), Some(0.0));
        seen.success("agy", reset + 1);
        let b = assemble(&[provider(1.0)], None, None, &seen, reset + 1);
        assert!(b.agents[2].out.is_none());
        assert_eq!(b.agents[2].room(reset + 1), Some(1.0));
    }

    /// A shared session's agent hits its limit: the session is marked out until
    /// the time it gave, the push is due once, and a reply after clears it.
    #[test]
    fn a_limit_message_marks_the_session_once() {
        use crate::daemon::Daemon;
        use crate::store::Store;
        use styr_core::event::{EventKind, EventSource, TextMode};
        use styr_core::ids::MessageId;
        use styr_core::ids::{AgentKind, NativeSessionRef};
        use styr_core::ipc::SessionUpdate;
        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        let native = NativeSessionRef::new(AgentKind::Codex, "n1");
        let update = SessionUpdate::for_native(native.clone());
        d.ingest(&update, EventSource::Daemon, vec![]).unwrap();
        let id = d.set_sharing(&native, true).unwrap();
        let say = |text: &str| {
            d.ingest(
                &update,
                EventSource::Hook,
                vec![EventKind::Error {
                    message: text.into(),
                    fatal: false,
                }],
            )
            .unwrap();
        };
        say("You've hit your usage limit. Try again in 2 hours.");
        let out = d.summary(&id).unwrap().unwrap().out_of_budget.unwrap();
        assert!(out.until_ms.unwrap() > styr_core::event::now_ms() + 7_000_000);
        assert_eq!(out.source, "session");
        assert!(d.take_budget_push(&id));
        assert!(!d.take_budget_push(&id), "once");
        say("You've hit your usage limit. Try again in 2 hours.");
        assert!(!d.take_budget_push(&id), "still the same stretch");
        assert_eq!(
            d.budget().agents[1].room(styr_core::event::now_ms()),
            Some(0.0)
        );
        d.ingest(
            &update,
            EventSource::Hook,
            vec![EventKind::AssistantMessage {
                message: MessageId("m".into()),
                text: "Done.".into(),
                mode: TextMode::Final,
            }],
        )
        .unwrap();
        assert!(d.summary(&id).unwrap().unwrap().out_of_budget.is_none());
    }
}
