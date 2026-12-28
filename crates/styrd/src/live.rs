//! The phone's Live Activity (Lock Screen and Dynamic Island): how many agents are
//! working or waiting for you, and the top few by agent · folder · status.
//!
//! While the app is open it runs the activity itself. When it's closed, this sends
//! the changes as APNs `liveactivity` pushes, to the running activity's token, or
//! starts one with the push-to-start token. Like notifications, these carry only
//! agent names, folder names, statuses and times; the one-line "what it wants"
//! (a command, a reply's first line) only with `styr push details` on, and never
//! through the relay.

use crate::daemon::{BusMsg, Daemon};
use crate::push::SendResult;
use serde::Serialize;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use styr_core::SessionStatus;
use styr_core::ipc::SessionSummary;

/// Wait this long after a change before pushing, so a burst becomes one update.
const DEBOUNCE: Duration = Duration::from_millis(1500);
/// At most this many rows on the activity.
const MAX_ROWS: usize = 3;
/// An agent that finished and has waited longer than this for your next message
/// leaves the activity (it stays in the app): hours of "Your turn" are only noise.
/// Approvals and questions stay, since they hold the agent up.
pub const STALE_TURN: Duration = Duration::from_secs(60 * 60);
/// How often to look again, so a turn that went stale leaves without another change.
const RECHECK: Duration = Duration::from_secs(5 * 60);

/// Must match `StyrmanActivityAttributes.ContentState` in the iOS app.
#[derive(Debug, Clone, PartialEq, Serialize, Default)]
pub struct LiveState {
    pub working: u32,
    pub needs: u32,
    pub rows: Vec<LiveRow>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LiveRow {
    pub agent: String,
    pub repo: String,
    /// "needs_approval", "waiting", "working" or "error".
    pub status: String,
    /// The session's id, so tapping the row opens it.
    pub session: String,
    /// Since when (seconds since 2001-01-01, Swift's `Date` encoding).
    pub since: f64,
    /// What it wants or is doing, in one line (only with details on).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<String>,
}

/// Seconds between 1970 and 2001 (Swift's reference date).
const SWIFT_EPOCH_OFFSET: f64 = 978_307_200.0;

/// "Run `cargo test`" → "cargo test" (the row already says it's asking).
fn line_of(s: &SessionSummary) -> Option<String> {
    let a = s.activity.as_deref()?.trim();
    let a = match (a.find('`'), a.rfind('`')) {
        (Some(o), Some(c)) if c > o + 1 && s.status == SessionStatus::NeedsApproval => &a[o + 1..c],
        _ => a,
    };
    (!a.is_empty()).then(|| a.chars().take(90).collect())
}

impl LiveState {
    pub fn is_idle(&self) -> bool {
        self.working == 0 && self.needs == 0
    }

    pub fn of(sessions: &[SessionSummary], details: bool) -> Self {
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        Self::of_at(sessions, details, now_ms)
    }

    pub fn of_at(sessions: &[SessionSummary], details: bool, now_ms: i64) -> Self {
        let stale_before = now_ms - STALE_TURN.as_millis() as i64;
        let mut live: Vec<&SessionSummary> = sessions
            .iter()
            .filter(|s| s.shared && s.status != SessionStatus::Done)
            .filter(|s| !(s.status == SessionStatus::Waiting && s.updated_ms < stale_before))
            .collect();
        // A helper that has answered waits for the agent that asked it, not you
        // (an approval it needs is still yours).
        live.retain(|s| !(s.helper_of.is_some() && s.status == SessionStatus::Waiting));
        // Waiting for you first, then working; newest first within each.
        live.sort_by_key(|s| (!s.status.needs_user(), std::cmp::Reverse(s.updated_ms)));
        let needs = live.iter().filter(|s| s.status.needs_user()).count() as u32;
        let working = live
            .iter()
            .filter(|s| s.status == SessionStatus::Working)
            .count() as u32;
        let rows = live
            .iter()
            .filter(|s| s.status.needs_user() || s.status == SessionStatus::Working)
            .take(MAX_ROWS)
            .map(|s| LiveRow {
                agent: crate::peers::agent_label(s.agent).to_owned(),
                repo: s
                    .cwd
                    .as_ref()
                    .and_then(|p| p.file_name())
                    .map(|n| n.to_string_lossy().chars().take(40).collect())
                    .unwrap_or_else(|| "session".into()),
                status: match s.status {
                    SessionStatus::NeedsApproval => "needs_approval",
                    SessionStatus::Waiting => "waiting",
                    SessionStatus::Error => "error",
                    _ => "working",
                }
                .into(),
                session: s.id.to_string(),
                since: s.updated_ms as f64 / 1000.0 - SWIFT_EPOCH_OFFSET,
                line: if details { line_of(s) } else { None },
            })
            .collect();
        Self {
            working,
            needs,
            rows,
        }
    }

    /// The headline for a push-to-start alert.
    fn headline(&self) -> String {
        match self.rows.first() {
            Some(r) if r.status == "working" => format!("{} is working in {}", r.agent, r.repo),
            Some(r) => format!("{} · {} needs you", r.agent, r.repo),
            None => "Your agents".into(),
        }
    }
}

/// The `aps` payload for a Live Activity push.
pub fn payload(event: &str, state: &LiveState, now_secs: u64) -> serde_json::Value {
    let mut aps = serde_json::json!({
        "timestamp": now_secs,
        "event": event,
        "content-state": state,
    });
    match event {
        "start" => {
            aps["attributes-type"] = "StyrmanActivityAttributes".into();
            aps["attributes"] = serde_json::json!({});
            aps["alert"] = serde_json::json!({"title": "Styrman", "body": state.headline()});
        }
        "end" => aps["dismissal-date"] = now_secs.into(),
        // An update changes the activity quietly: no banner over what you're doing.
        // The notification for whatever needs you is the one that speaks up.
        _ => {}
    }
    serde_json::json!({ "aps": aps })
}

/// Keep closed apps' Live Activities in step with the sessions.
pub async fn run(daemon: Arc<Daemon>, mut stop: tokio::sync::watch::Receiver<bool>) {
    let mut bus = daemon.subscribe();
    // What each device's activity last showed.
    let mut shown: HashMap<String, LiveState> = HashMap::new();
    let mut recheck = tokio::time::interval(RECHECK);
    recheck.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = stop.wait_for(|v| *v) => return,
            _ = recheck.tick() => {}
            m = bus.recv() => match m {
                Ok(BusMsg::ProjectsChanged | BusMsg::QuietChanged | BusMsg::RecoveryChanged | BusMsg::PipelineWake | BusMsg::TasksChanged | BusMsg::IdeasChanged | BusMsg::NotesChanged | BusMsg::DoneChanged | BusMsg::BriefsChanged | BusMsg::SessionChanged(_) | BusMsg::LiveTokens | BusMsg::Preview(..) | BusMsg::Screen(..) | BusMsg::TerminalFrame(..)) => {}
                Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(_) => return,
            },
        }
        // Collect the rest of the burst.
        let quiet = tokio::time::sleep(DEBOUNCE);
        tokio::pin!(quiet);
        loop {
            tokio::select! {
                _ = &mut quiet => break,
                _ = stop.wait_for(|v| *v) => return,
                m = bus.recv() => if matches!(m, Err(tokio::sync::broadcast::error::RecvError::Closed)) { return },
            }
        }
        let Some(pusher) = daemon.pusher() else {
            continue;
        };
        if !pusher.supports_apns() {
            continue;
        }
        let Ok(sessions) = daemon.summaries(false) else {
            continue;
        };
        // The one-line text only with details on, and never through a relay.
        let details = pusher.apns_details();
        let state = LiveState::of(&sessions, details);
        let Ok(devices) = daemon.lock_store_devices() else {
            continue;
        };
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        for d in devices.into_iter().filter(|d| !d.revoked) {
            // An open app runs its own activity.
            if daemon.is_device_live(&d.id)
                || daemon.check(&d.id, crate::api::Need::Read, None).is_err()
            {
                shown.remove(&d.id);
                continue;
            }
            let env = d.push_env.clone().unwrap_or_else(|| "sandbox".into());
            let (token, event, start) = match (&d.activity_token, &d.start_token) {
                (Some(t), _) if state.is_idle() => (t.clone(), "end", false),
                (Some(t), _) => (t.clone(), "update", false),
                (None, Some(t)) if !state.is_idle() => (t.clone(), "start", true),
                _ => continue,
            };
            if shown.get(&d.id) == Some(&state) {
                continue;
            }
            let priority = if event == "update" && state.needs == 0 {
                5
            } else {
                10
            };
            let r = pusher
                .send_live(&token, &env, &payload(event, &state, now), priority)
                .await;
            match &r {
                SendResult::Sent => {
                    tracing::info!(device = %d.id, event, working = state.working, needs = state.needs, "live activity push");
                    shown.insert(d.id.clone(), state.clone());
                    if event == "end" {
                        let _ = daemon.set_activity_token_quiet(&d.id, false, None);
                    }
                }
                SendResult::BadToken(why) => {
                    tracing::info!(device = %d.id, %why, "live activity token gone; forgetting it");
                    let _ = daemon.set_activity_token_quiet(&d.id, start, None);
                }
                SendResult::Failed(why) => {
                    tracing::warn!(device = %d.id, %why, "live activity push failed")
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(
        agent: styr_core::ids::AgentKind,
        repo: &str,
        status: SessionStatus,
        updated: i64,
    ) -> SessionSummary {
        serde_json::from_value(serde_json::json!({
            "id": format!("{repo}-{updated}"), "agent": agent, "native_id": repo, "cwd": format!("/Users/me/{repo}"),
            "title": "secret prompt text", "model": null, "shared": true, "status": status,
            "created_ms": 0, "updated_ms": updated, "last_seq": 1,
            "activity": "Run `rm -rf secret`"
        }))
        .unwrap()
    }

    #[test]
    fn summarises_without_any_session_content() {
        use styr_core::ids::AgentKind::*;
        let st = LiveState::of(
            &[
                s(Claude, "harbor", SessionStatus::Working, 3),
                s(Codex, "lighthouse", SessionStatus::NeedsApproval, 1),
                s(Antigravity, "beacon", SessionStatus::Done, 9),
                s(Claude, "dotfiles", SessionStatus::Working, 5),
            ],
            false,
        );
        assert_eq!((st.working, st.needs), (2, 1));
        let rows: Vec<_> = st
            .rows
            .iter()
            .map(|r| (r.agent.as_str(), r.repo.as_str(), r.status.as_str()))
            .collect();
        assert_eq!(
            rows,
            [
                ("Codex", "lighthouse", "needs_approval"),
                ("Claude", "dotfiles", "working"),
                ("Claude", "harbor", "working")
            ]
        );
        let p = payload("update", &st, 100).to_string();
        assert!(
            !p.contains("secret"),
            "no titles or activity in the push: {p}"
        );
        assert!(!p.contains("\"alert\""), "an update is quiet: {p}");
        let start = payload("start", &st, 100);
        assert_eq!(start["aps"]["attributes-type"], "StyrmanActivityAttributes");
        assert_eq!(
            start["aps"]["alert"]["body"],
            "Codex · lighthouse needs you"
        );
        assert!(LiveState::of(&[], false).is_idle());
        assert_eq!(st.rows[0].since, 0.001 - SWIFT_EPOCH_OFFSET);

        // With details on: what each wants, in a line (the command, for an approval).
        let st = LiveState::of(
            &[s(Codex, "lighthouse", SessionStatus::NeedsApproval, 1)],
            true,
        );
        assert_eq!(st.rows[0].line.as_deref(), Some("rm -rf secret"));
    }

    #[test]
    fn a_helper_that_answered_doesnt_need_you() {
        use styr_core::ids::AgentKind::*;
        let mut done = s(Codex, "lighthouse", SessionStatus::Waiting, 2);
        done.helper_of = Some("asker".into());
        let mut asking = s(Codex, "beacon", SessionStatus::NeedsApproval, 3);
        asking.helper_of = Some("asker".into());
        let st = LiveState::of(
            &[s(Claude, "harbor", SessionStatus::Working, 1), done, asking],
            false,
        );
        assert_eq!(
            (st.working, st.needs),
            (1, 1),
            "its approval is still yours"
        );
        assert_eq!(st.rows.len(), 2);
    }

    #[test]
    fn a_turn_waiting_for_hours_leaves_the_activity() {
        use styr_core::ids::AgentKind::*;
        let hour = 3_600_000;
        let now = 10 * hour;
        let sessions = [
            s(Claude, "grepp", SessionStatus::Waiting, now - 7 * hour),
            s(Claude, "bylta", SessionStatus::Waiting, now - 5 * 60_000),
            s(
                Codex,
                "beacon",
                SessionStatus::NeedsApproval,
                now - 7 * hour,
            ),
        ];
        let st = LiveState::of_at(&sessions, false, now);
        let repos: Vec<_> = st.rows.iter().map(|r| r.repo.as_str()).collect();
        assert_eq!(repos, ["bylta", "beacon"], "an approval stays however old");
        assert_eq!(st.needs, 2);
        assert!(LiveState::of_at(&sessions[..1], false, now).is_idle());
    }
}
