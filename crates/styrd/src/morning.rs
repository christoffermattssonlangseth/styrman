//! Morning brief: what every shared session did in a span, what waits for you and
//! what broke. [`compute`] is pure over the store plus what the daemon knows in
//! memory ([`Extras`]); `Daemon::morning_brief` gathers that.

use super::Daemon;
use crate::store::Store;
use anyhow::Result;
use std::collections::HashMap;
use std::path::Path;
use styr_core::SessionStatus;
use styr_core::deck::{DeckState, DeckSummary};
use styr_core::event::{EventKind, ToolInfo, TurnEndReason};
use styr_core::ids::{AgentKind, SessionId};
use styr_core::ipc::{AgentCheck, SessionSummary};
use styr_core::morning::{
    BriefBroke, BriefWaiting, BriefWork, BrokeKind, DEFAULT_SPAN_MS, MorningBrief, WaitingKind,
};

/// A brief never reads further back than this (it reads every event since then).
const MAX_SPAN_MS: i64 = 3 * 24 * 3600 * 1000;
const MAX_LINE: usize = 140;
const MAX_FILES: usize = 8;
/// The last time any phone (or the CLI) opened the brief.
const SEEN_KEY: &str = "brief.seen";

/// What the daemon knows beside the store's events.
#[derive(Default)]
pub struct Extras {
    pub sessions: Vec<SessionSummary>,
    /// Open permission requests: session, the tool asking, since when.
    pub pending: Vec<(SessionId, ToolInfo, i64)>,
    pub decks: Vec<DeckSummary>,
    pub checks: Vec<(AgentKind, AgentCheck)>,
    pub warnings: Vec<String>,
}

pub fn compute(store: &Store, since_ms: i64, now_ms: i64, x: &Extras) -> Result<MorningBrief> {
    let by_id: HashMap<&SessionId, &SessionSummary> =
        x.sessions.iter().map(|s| (&s.id, s)).collect();
    let label = |id: &SessionId| -> String {
        by_id
            .get(id)
            .map(|s| session_label(s))
            .unwrap_or_else(|| "A session".to_owned())
    };

    let worked = super::digest::compute(store, since_ms)?
        .into_iter()
        .filter(|d| d.turns > 0)
        .filter_map(|d| {
            let s = by_id.get(&d.session)?;
            Some(BriefWork {
                agent: s.agent,
                folder: folder_name(s.cwd.as_deref()),
                title: s.name.clone().or_else(|| s.title.clone()),
                turns: d.turns,
                outcome: d.last_answer.as_deref().and_then(one_line),
                files: d
                    .edits
                    .iter()
                    .take(MAX_FILES)
                    .map(|f| relative(f, s.cwd.as_deref()))
                    .collect(),
                running: s.status != SessionStatus::Done,
                last_ms: d.last_ms,
                session: d.session,
            })
        })
        .collect();

    let mut waiting: Vec<BriefWaiting> = x
        .pending
        .iter()
        .filter(|(id, ..)| by_id.contains_key(id))
        .map(|(id, tool, at)| {
            let question = tool.name == "AskUserQuestion" || tool.name == "terminal";
            BriefWaiting {
                kind: if question {
                    WaitingKind::Question
                } else {
                    WaitingKind::Approval
                },
                session: Some(id.clone()),
                deck: None,
                title: label(id),
                detail: if tool.name == "AskUserQuestion" {
                    tool.input["questions"][0]["question"]
                        .as_str()
                        .and_then(one_line)
                } else if tool.name == "terminal" {
                    Some("Waiting for you in its terminal".to_owned())
                } else {
                    one_line(&tool.title)
                },
                since_ms: *at,
            }
        })
        .collect();
    waiting.extend(
        x.decks
            .iter()
            .filter(|d| d.state == DeckState::Open)
            .map(|d| BriefWaiting {
                kind: WaitingKind::Deck,
                session: None,
                deck: Some(d.id.clone()),
                title: d.title.clone(),
                detail: Some(format!("{} of {} answered", d.answered, d.total)),
                since_ms: d.created_ms,
            }),
    );
    waiting.sort_by_key(|w| w.since_ms);

    let mut broke = failures(store, since_ms, &label)?;
    let mut check_lines = vec![];
    for (agent, c) in &x.checks {
        if !c.ok && c.at_ms > since_ms {
            let line = super::agent_watch::check_line(*agent, c);
            check_lines.push(line.clone());
            broke.push(BriefBroke {
                kind: BrokeKind::AgentCheck,
                session: None,
                title: format!(
                    "{} {} check failed",
                    super::agent_watch::agent_name(*agent),
                    c.version
                ),
                detail: Some(line),
                at_ms: c.at_ms,
            });
        }
    }
    broke.sort_by_key(|b| std::cmp::Reverse(b.at_ms));
    broke.extend(
        x.warnings
            .iter()
            .filter(|w| !check_lines.contains(w))
            .map(|w| BriefBroke {
                kind: BrokeKind::Warning,
                session: None,
                title: "Warning".to_owned(),
                detail: Some(w.clone()),
                at_ms: 0,
            }),
    );

    Ok(MorningBrief {
        since_ms,
        until_ms: now_ms,
        worked,
        waiting,
        broke,
    })
}

/// Failed turns (the latest per session) and sessions that ended mid-turn or on a
/// fatal error. An agent quitting while idle is not a failure.
fn failures(
    store: &Store,
    since_ms: i64,
    label: &dyn Fn(&SessionId) -> String,
) -> Result<Vec<BriefBroke>> {
    let mut out: Vec<BriefBroke> = vec![];
    let mut failed: HashMap<SessionId, BriefBroke> = HashMap::new();
    let mut in_turn: HashMap<SessionId, bool> = HashMap::new();
    let mut fatal: HashMap<SessionId, String> = HashMap::new();
    for (id, at, kind) in store.shared_events_after(since_ms)? {
        match kind {
            EventKind::TurnStarted { .. } => {
                in_turn.insert(id, true);
            }
            EventKind::TurnEnded {
                reason,
                last_message,
                ..
            } => {
                in_turn.insert(id.clone(), false);
                if reason == TurnEndReason::Failed {
                    failed.insert(
                        id.clone(),
                        BriefBroke {
                            kind: BrokeKind::FailedTurn,
                            title: label(&id),
                            detail: Some(
                                last_message
                                    .as_deref()
                                    .and_then(one_line)
                                    .unwrap_or_else(|| "A turn failed".to_owned()),
                            ),
                            session: Some(id),
                            at_ms: at,
                        },
                    );
                }
            }
            EventKind::Error {
                message,
                fatal: true,
            } => {
                fatal.insert(id, message);
            }
            EventKind::SessionEnded { reason } => {
                let mid_turn = in_turn.remove(&id).unwrap_or(false);
                let error = fatal.remove(&id);
                if mid_turn || error.is_some() {
                    let detail = error
                        .or(reason)
                        .and_then(|r| one_line(&r))
                        .unwrap_or_else(|| "It ended in the middle of a turn".to_owned());
                    out.push(BriefBroke {
                        kind: BrokeKind::SessionDied,
                        title: label(&id),
                        session: Some(id),
                        detail: Some(detail),
                        at_ms: at,
                    });
                }
            }
            _ => {}
        }
    }
    out.extend(failed.into_values());
    Ok(out)
}

fn session_label(s: &SessionSummary) -> String {
    let name = s.name.as_deref().or(s.title.as_deref());
    match (folder_name(s.cwd.as_deref()), name) {
        (Some(f), Some(t)) => format!("{f} · {t}"),
        (Some(f), None) => f,
        (None, Some(t)) => t.to_owned(),
        (None, None) => format!("{} session", super::agent_watch::agent_name(s.agent)),
    }
}

fn folder_name(cwd: Option<&Path>) -> Option<String> {
    Some(cwd?.file_name()?.to_string_lossy().into_owned())
}

fn relative(file: &str, cwd: Option<&Path>) -> String {
    cwd.and_then(|c| Path::new(file).strip_prefix(c).ok())
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| file.to_owned())
}

/// The first non-empty line, without Markdown heading marks, at most [`MAX_LINE`] chars.
fn one_line(text: &str) -> Option<String> {
    let line = text
        .lines()
        .map(|l| l.trim().trim_start_matches('#').trim())
        .find(|l| !l.is_empty())?;
    if line.chars().count() <= MAX_LINE {
        return Some(line.to_owned());
    }
    let mut out: String = line.chars().take(MAX_LINE - 1).collect();
    out.truncate(out.trim_end().len());
    out.push('…');
    Some(out)
}

/// The span to cover when none is given: since `device` last opened the brief, else
/// since anyone did, else [`DEFAULT_SPAN_MS`]; never more than [`MAX_SPAN_MS`].
pub fn default_since(seen_device: Option<i64>, seen_any: Option<i64>, now_ms: i64) -> i64 {
    seen_device
        .or(seen_any)
        .unwrap_or(now_ms - DEFAULT_SPAN_MS)
        .max(now_ms - MAX_SPAN_MS)
}

fn seen_key(device: Option<&str>) -> String {
    match device {
        Some(d) => format!("{SEEN_KEY}.{d}"),
        None => SEEN_KEY.to_owned(),
    }
}

impl Daemon {
    /// The brief since `since_ms`, or since `device` last looked (see [`default_since`]).
    pub fn morning_brief(
        &self,
        since_ms: Option<i64>,
        device: Option<&str>,
    ) -> Result<MorningBrief> {
        let now = super::now_ms();
        let since = match since_ms {
            Some(s) => s.max(now - MAX_SPAN_MS),
            None => {
                let g = self.lock();
                let read = |k: String| g.store.meta(&k).ok().flatten().and_then(|v| v.parse().ok());
                let device_seen = device.and_then(|d| read(seen_key(Some(d))));
                default_since(device_seen, read(seen_key(None)), now)
            }
        };
        let sessions = self.summaries(false)?;
        let pending = {
            let g = self.lock();
            let mut list = vec![];
            for s in &sessions {
                let Some(t) = g.trackers.get(&s.id) else {
                    continue;
                };
                for r in t.open_requests() {
                    if let Some((tool, _)) = g.store.permission_request(&s.id, r)? {
                        list.push((s.id.clone(), tool, s.spoke_ms.unwrap_or(s.updated_ms)));
                    }
                }
            }
            list
        };
        let extras = Extras {
            pending,
            decks: self.list_decks().unwrap_or_default(),
            checks: AgentKind::ALL
                .into_iter()
                .filter_map(|a| Some((a, self.last_check(a)?)))
                .collect(),
            warnings: self.warnings(),
            sessions,
        };
        compute(&self.lock().store, since, now, &extras)
    }

    /// `device` (or the CLI, `None`) has seen the brief up to now.
    pub fn mark_brief_seen(&self, device: Option<&str>) -> Result<()> {
        let now = super::now_ms().to_string();
        let mut g = self.lock();
        g.store.set_meta(&seen_key(None), &now)?;
        if device.is_some() {
            g.store.set_meta(&seen_key(device), &now)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use styr_core::deck::DeckLabels;
    use styr_core::event::{EventSource, ToolKind};
    use styr_core::ids::{MessageId, NativeSessionRef};
    use styr_core::ipc::SessionUpdate;

    fn session(store: &mut Store, native: &str, cwd: &str) -> SessionSummary {
        let (rec, _) = store
            .upsert_session(
                &SessionUpdate {
                    native: Some(NativeSessionRef::new(AgentKind::Claude, native)),
                    cwd: Some(cwd.into()),
                    ..Default::default()
                },
                100,
            )
            .unwrap();
        store.set_shared(&rec.id, true, 100).unwrap();
        SessionSummary {
            id: rec.id,
            agent: AgentKind::Claude,
            native_id: native.into(),
            cwd: Some(PathBuf::from(cwd)),
            title: Some(format!("{native} title")),
            model: None,
            shared: true,
            worker: false,
            status: SessionStatus::Waiting,
            created_ms: 100,
            updated_ms: 100,
            last_seq: 0,
            spoke_ms: None,
            in_terminal_wrapper: false,
            accepts_prompts: false,
            activity: None,
            mode: None,
            helper_of: None,
            asked_by: None,
            name: None,
            effort: None,
            outdated: false,
            behind: false,
        }
    }

    fn add(store: &mut Store, id: &SessionId, at: i64, kind: EventKind) {
        store.append(id, EventSource::Hook, kind, at).unwrap();
    }

    fn turn(store: &mut Store, id: &SessionId, at: i64, reason: TurnEndReason, msg: &str) {
        add(store, id, at, EventKind::TurnStarted { turn: None });
        add(
            store,
            id,
            at + 1,
            EventKind::TurnEnded {
                turn: None,
                reason,
                last_message: Some(msg.into()),
            },
        );
    }

    fn tool(name: &str, title: &str, input: serde_json::Value) -> ToolInfo {
        ToolInfo {
            name: name.into(),
            kind: ToolKind::Execute,
            title: title.into(),
            input,
            locations: vec![],
        }
    }

    #[test]
    fn worked_lists_sessions_with_turns_in_the_span() {
        let mut store = Store::open_in_memory().unwrap();
        let a = session(&mut store, "a", "/w/styrman");
        let mut b = session(&mut store, "b", "/w/lunta");
        b.status = SessionStatus::Done;
        let old = session(&mut store, "old", "/w/old");
        turn(&mut store, &old.id, 500, TurnEndReason::EndTurn, "before");
        turn(&mut store, &a.id, 2000, TurnEndReason::EndTurn, "first");
        add(
            &mut store,
            &a.id,
            2100,
            EventKind::AssistantMessage {
                message: MessageId::from("m"),
                text: "## Done\nAll tests pass.".into(),
                mode: styr_core::event::TextMode::Final,
            },
        );
        add(
            &mut store,
            &a.id,
            2150,
            EventKind::ToolCall {
                call: "c".into(),
                tool: ToolInfo {
                    kind: ToolKind::Edit,
                    locations: vec!["/w/styrman/src/lib.rs".into()],
                    ..tool("Edit", "Edit", serde_json::json!({}))
                },
                status: styr_core::event::ToolStatus::Completed,
                output: None,
            },
        );
        turn(&mut store, &a.id, 2200, TurnEndReason::EndTurn, "");
        turn(&mut store, &b.id, 3000, TurnEndReason::EndTurn, "Merged.");
        let x = Extras {
            sessions: vec![a.clone(), b.clone(), old],
            ..Default::default()
        };
        let brief = compute(&store, 1000, 5000, &x).unwrap();
        assert_eq!(brief.worked.len(), 2, "{:?}", brief.worked);
        let (wb, wa) = (&brief.worked[0], &brief.worked[1]);
        assert_eq!((wb.session.clone(), wb.running), (b.id, false));
        assert_eq!(wb.outcome.as_deref(), Some("Merged."));
        assert_eq!(wa.session, a.id);
        assert_eq!(wa.turns, 2);
        assert!(wa.running);
        assert_eq!(wa.folder.as_deref(), Some("styrman"));
        assert_eq!(wa.title.as_deref(), Some("a title"));
        assert_eq!(wa.outcome.as_deref(), Some("Done"));
        assert_eq!(wa.files, vec!["src/lib.rs".to_owned()]);
        assert!(brief.waiting.is_empty() && brief.broke.is_empty());
        assert_eq!(brief.headline(), "2 sessions worked");
    }

    #[test]
    fn waiting_has_approvals_questions_and_open_decks_oldest_first() {
        let mut store = Store::open_in_memory().unwrap();
        let a = session(&mut store, "a", "/w/styrman");
        let deck = |id: &str, state, created_ms| DeckSummary {
            id: id.into(),
            title: format!("deck {id}"),
            source: "s".into(),
            folder: "/w".into(),
            state,
            answered: 1,
            total: 4,
            created_ms,
            labels: DeckLabels::parse("right=yes,left=no").unwrap(),
        };
        let x = Extras {
            sessions: vec![a.clone()],
            pending: vec![
                (
                    a.id.clone(),
                    tool("Bash", "Run `cargo test`", serde_json::json!({})),
                    300,
                ),
                (
                    a.id.clone(),
                    tool(
                        "AskUserQuestion",
                        "Question",
                        serde_json::json!({"questions": [{"question": "Which one?"}]}),
                    ),
                    100,
                ),
                // A session that's gone (forgotten) isn't listed.
                (
                    SessionId::from("gone"),
                    tool("Bash", "x", serde_json::json!({})),
                    1,
                ),
            ],
            decks: vec![
                deck("open", DeckState::Open, 200),
                deck("done", DeckState::Done, 50),
            ],
            ..Default::default()
        };
        let brief = compute(&store, 1000, 5000, &x).unwrap();
        let kinds: Vec<_> = brief.waiting.iter().map(|w| w.kind).collect();
        assert_eq!(
            kinds,
            [
                WaitingKind::Question,
                WaitingKind::Deck,
                WaitingKind::Approval
            ]
        );
        assert_eq!(brief.waiting[0].detail.as_deref(), Some("Which one?"));
        assert_eq!(brief.waiting[0].title, "styrman · a title");
        assert_eq!(brief.waiting[1].deck.as_deref(), Some("open"));
        assert_eq!(brief.waiting[1].detail.as_deref(), Some("1 of 4 answered"));
        assert_eq!(brief.waiting[2].detail.as_deref(), Some("Run `cargo test`"));
    }

    #[test]
    fn broke_has_failed_turns_dead_sessions_failed_checks_and_warnings() {
        let mut store = Store::open_in_memory().unwrap();
        let a = session(&mut store, "a", "/w/a");
        let b = session(&mut store, "b", "/w/b");
        let c = session(&mut store, "c", "/w/c");
        let d = session(&mut store, "d", "/w/d");
        turn(
            &mut store,
            &a.id,
            2000,
            TurnEndReason::Failed,
            "API error: overloaded",
        );
        // b dies mid-turn.
        add(
            &mut store,
            &b.id,
            2500,
            EventKind::TurnStarted { turn: None },
        );
        add(
            &mut store,
            &b.id,
            2600,
            EventKind::SessionEnded {
                reason: Some("the agent process exited".into()),
            },
        );
        // c quits while idle: fine.
        turn(&mut store, &c.id, 2700, TurnEndReason::EndTurn, "ok");
        add(
            &mut store,
            &c.id,
            2800,
            EventKind::SessionEnded {
                reason: Some("prompt_input_exit".into()),
            },
        );
        // d couldn't start.
        add(
            &mut store,
            &d.id,
            2900,
            EventKind::Error {
                message: "claude: not found".into(),
                fatal: true,
            },
        );
        add(
            &mut store,
            &d.id,
            2901,
            EventKind::SessionEnded {
                reason: Some("claude: not found".into()),
            },
        );
        let failed = AgentCheck {
            version: "2.3".into(),
            at_ms: 3000,
            ok: false,
            failures: vec!["its menu didn't read".into()],
            automatic: true,
        };
        let old = AgentCheck {
            at_ms: 10,
            ..failed.clone()
        };
        let line = super::super::agent_watch::check_line(AgentKind::Claude, &failed);
        let x = Extras {
            sessions: vec![a.clone(), b.clone(), c, d.clone()],
            checks: vec![(AgentKind::Claude, failed), (AgentKind::Codex, old)],
            warnings: vec![line, "Codex hooks need trust".into()],
            ..Default::default()
        };
        let brief = compute(&store, 1000, 5000, &x).unwrap();
        let got: Vec<_> = brief
            .broke
            .iter()
            .map(|b| {
                (
                    b.kind,
                    b.session.clone(),
                    b.detail.clone().unwrap_or_default(),
                )
            })
            .collect();
        assert_eq!(
            got,
            vec![
                (BrokeKind::AgentCheck, None, got[0].2.clone()),
                (
                    BrokeKind::SessionDied,
                    Some(d.id),
                    "claude: not found".into()
                ),
                (
                    BrokeKind::SessionDied,
                    Some(b.id),
                    "the agent process exited".into()
                ),
                (
                    BrokeKind::FailedTurn,
                    Some(a.id),
                    "API error: overloaded".into()
                ),
                (BrokeKind::Warning, None, "Codex hooks need trust".into()),
            ]
        );
        assert_eq!(brief.broke[0].title, "Claude Code 2.3 check failed");
    }

    #[test]
    fn default_span_is_since_last_look_else_16_hours_capped_at_3_days() {
        let now = 10 * 24 * 3600 * 1000;
        assert_eq!(default_since(Some(5), Some(7), now), now - MAX_SPAN_MS);
        assert_eq!(default_since(Some(now - 60), Some(now - 10), now), now - 60);
        assert_eq!(default_since(None, Some(now - 10), now), now - 10);
        assert_eq!(default_since(None, None, now), now - DEFAULT_SPAN_MS);
    }

    #[test]
    fn one_line_takes_the_first_line_and_trims() {
        assert_eq!(one_line("\n\n# Title\nbody").as_deref(), Some("Title"));
        assert_eq!(one_line("  ").as_deref(), None);
        let long = "x".repeat(300);
        let l = one_line(&long).unwrap();
        assert_eq!(l.chars().count(), MAX_LINE);
        assert!(l.ends_with('…'));
    }
}
