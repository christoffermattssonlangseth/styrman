//! Each agent's budget, from every source Styrman can read without new secrets:
//! Karv's quota export, the rate-limit snapshots Codex writes into its session
//! logs, and the "usage limit reached … resets at" messages agents show (seen in
//! a session's events, or in Claude Code's transcripts). Never reads auth files.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use styr_core::budget::{
    AGENTS, AgentBudget, Budget, BudgetOut, BudgetWindow, limit_hit, parse_rfc3339_utc, window_kind,
};
use styr_core::phone::UsageProvider;

const TAIL_BYTES: u64 = 256 * 1024;
const STATE_FILE: &str = "budget.json";
const WEEK_MS: i64 = 7 * 86_400_000;

/// Limit messages Styrman saw in sessions: kept on disk, so a restart remembers.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Seen {
    #[serde(default)]
    pub agents: BTreeMap<String, BudgetOut>,
    #[serde(default)]
    pub sessions: BTreeMap<String, BudgetOut>,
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
        let a = self
            .agents
            .entry(agent.into())
            .or_insert_with(|| out.clone());
        if a.seen_at_ms <= out.seen_at_ms {
            *a = out;
        }
        // Old entries go.
        self.sessions.retain(|_, o| now - o.seen_at_ms < WEEK_MS);
        fresh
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
    for p in karv {
        let Some(name) = karv_agent(&p.id) else {
            continue;
        };
        let i = get(&mut agents, name);
        for w in &p.windows {
            agents[i].add(BudgetWindow {
                kind: window_kind(w.window_seconds, &w.title),
                used_fraction: w.used_fraction,
                resets_at_ms: (w.resets_at_ms > 0).then_some(w.resets_at_ms),
                source: "karv".into(),
                observed_at_ms: p.observed_at_ms,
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
        if a.out.as_ref().is_some_and(|o| !o.active(now)) {
            a.out = None;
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
        let Some(line) = text.lines().rev().find(|l| l.contains("\"rate_limits\"")) else {
            continue;
        };
        let Some((at, ws)) = codex_line(line) else {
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
                kind: window_kind(minutes.map(|m| m * 60.0), k),
                used_fraction: used.clamp(0.0, 1.0),
                resets_at_ms: resets,
                source: "codex-log".into(),
                observed_at_ms: at,
            })
        })
        .collect();
    (!ws.is_empty()).then_some((at, ws))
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

fn home() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}

/// Read every source now.
pub fn read(seen: &Seen, now: i64) -> Budget {
    let codex_home = std::env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .or_else(|| home().map(|h| h.join(".codex")));
    let claude_home = std::env::var_os("CLAUDE_CONFIG_DIR")
        .map(PathBuf::from)
        .or_else(|| home().map(|h| h.join(".claude")));
    assemble(
        &crate::usage::read(),
        codex_home.as_deref().and_then(codex_windows),
        claude_home.as_deref().and_then(claude_log_out),
        seen,
        now,
    )
}

impl crate::daemon::Daemon {
    /// Limit messages seen in sessions (budget.json in the data folder).
    pub(crate) fn budget_seen(&self) -> Seen {
        self.data_dir_path()
            .map(|d| Seen::load(&d))
            .unwrap_or_default()
    }

    /// Each agent's budget now, with whether it's installed and verified.
    pub fn budget(&self) -> Budget {
        let now = styr_core::event::now_ms();
        let mut b = read(&self.budget_seen(), now);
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

    const LINE: &str = r#"{"timestamp":"2026-12-08T22:11:07.865Z","ordinal":5,"type":"event_msg","payload":{"type":"token_count","info":null,"rate_limits":{"limit_id":"codex","primary":{"used_percent":13.0,"window_minutes":300,"resets_at":1796772044},"secondary":{"used_percent":94.0,"window_minutes":10080,"resets_at":1796889184},"credits":{"has_credits":false}}}}"#;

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
        assert_eq!(ws[0].source, "codex-log");
        assert!(codex_windows(&home.path().join("none")).is_none());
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
        assert_eq!(weekly.source, "codex-log", "fresher than Karv's");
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
}
