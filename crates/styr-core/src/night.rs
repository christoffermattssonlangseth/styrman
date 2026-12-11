//! Night runs (docs/night-runs.md): wire types shared by styrd, the CLI and the app.
//!
//! JSON is snake_case. Optional fields are sent as `null` (not left out), as in the
//! design doc, so the app can rely on every key being there.

use crate::ids::AgentKind;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum NightKind {
    #[default]
    Confirm,
    Explore,
}

impl NightKind {
    pub fn as_str(self) -> &'static str {
        match self {
            NightKind::Confirm => "confirm",
            NightKind::Explore => "explore",
        }
    }
}

/// `planned → locked → building → frozen → evaluating → analysing → reported`,
/// or `stopped` (at the budget, with a partial report) or `failed`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NightState {
    Planned,
    Locked,
    Building,
    Frozen,
    Evaluating,
    Analysing,
    Reported,
    Stopped,
    Failed,
}

impl NightState {
    pub fn as_str(self) -> &'static str {
        match self {
            NightState::Planned => "planned",
            NightState::Locked => "locked",
            NightState::Building => "building",
            NightState::Frozen => "frozen",
            NightState::Evaluating => "evaluating",
            NightState::Analysing => "analysing",
            NightState::Reported => "reported",
            NightState::Stopped => "stopped",
            NightState::Failed => "failed",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "planned" => NightState::Planned,
            "locked" => NightState::Locked,
            "building" => NightState::Building,
            "frozen" => NightState::Frozen,
            "evaluating" => NightState::Evaluating,
            "analysing" => NightState::Analysing,
            "reported" => NightState::Reported,
            "stopped" => NightState::Stopped,
            "failed" => NightState::Failed,
            _ => return None,
        })
    }

    /// Finished: nothing more will happen to it.
    pub fn is_done(self) -> bool {
        matches!(
            self,
            NightState::Reported | NightState::Stopped | NightState::Failed
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Better,
    NotBetter,
    Worse,
    Disqualified,
    Incomplete,
}

impl Verdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Verdict::Better => "better",
            Verdict::NotBetter => "not_better",
            Verdict::Worse => "worse",
            Verdict::Disqualified => "disqualified",
            Verdict::Incomplete => "incomplete",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "better" => Verdict::Better,
            "not_better" => Verdict::NotBetter,
            "worse" => Verdict::Worse,
            "disqualified" => Verdict::Disqualified,
            "incomplete" => Verdict::Incomplete,
            _ => return None,
        })
    }
}

/// The primary metric: variant minus baseline, paired by task, with a bootstrap CI.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PrimaryStat {
    pub metric: String,
    pub delta: f64,
    pub ci_low: f64,
    pub ci_high: f64,
    /// `delta` over the baseline's mean (-0.23 = 23% lower).
    pub relative: Option<f64>,
}

/// A guardrail: "not worse" when the CI's bad-side bound stays within the margin.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GuardrailStat {
    pub metric: String,
    pub delta: f64,
    pub ci_low: f64,
    pub ci_high: f64,
    pub margin: f64,
    pub ok: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NightVariant {
    /// `baseline` for the baseline.
    pub name: String,
    pub commit: Option<String>,
    /// `waiting`, `checking_out`, `frozen`, `evaluating`, `done`, `disqualified`, `stopped`.
    pub state: String,
    pub progress: f64,
    pub tasks_done: u32,
    pub tasks_total: u32,
    pub verdict: Option<Verdict>,
    #[serde(default)]
    pub primary: Option<PrimaryStat>,
    #[serde(default)]
    pub guardrails: Vec<GuardrailStat>,
    /// Why it was disqualified ("changed eval/score.py").
    pub disqualified: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NightStage {
    /// `build`, `evaluate`, `analyse`.
    pub name: String,
    pub started_ms: Option<i64>,
    pub finished_ms: Option<i64>,
}

/// One attempt of an explore night: an agent in its own worktree and branch,
/// working on the direction (or one idea).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NightAttempt {
    /// 0-based, in the plan's order (ideas first).
    pub index: u32,
    pub agent: AgentKind,
    /// What it works on, one line (the idea, or the direction); the attempt log's
    /// title once there is one.
    pub title: String,
    #[serde(default)]
    pub idea_id: Option<String>,
    /// The idea's number in the folder's list when the night was locked.
    #[serde(default)]
    pub idea_number: Option<u32>,
    #[serde(default)]
    pub session: Option<String>,
    #[serde(default)]
    pub branch: Option<String>,
    /// `waiting`, `running`, `done`, `stopped`, `skipped`, `failed`.
    pub state: String,
    #[serde(default)]
    pub started_ms: Option<i64>,
    #[serde(default)]
    pub finished_ms: Option<i64>,
    /// Minutes it may work.
    pub minutes: u32,
    /// Time used over its minutes (1 when it ended).
    pub progress: f64,
    /// Why it was skipped, stopped or failed ("codex near its limit (5h 92%)").
    #[serde(default)]
    pub note: Option<String>,
    /// Once it ended: `lead` or `dead_end`.
    #[serde(default)]
    pub outcome: Option<String>,
}

/// A number the plan's `eval` printed: exploratory, never a verdict.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvalNumber {
    pub name: String,
    pub value: f64,
    /// The same number on the base, when it ran there.
    #[serde(default)]
    pub base: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NightLead {
    pub title: String,
    pub evidence: String,
    #[serde(default)]
    pub result_ids: Vec<String>,
    pub branch: Option<String>,
    /// The attempt it came from.
    #[serde(default)]
    pub attempt: u32,
    #[serde(default)]
    pub agent: Option<AgentKind>,
    #[serde(default)]
    pub session: Option<String>,
    #[serde(default)]
    pub commits: u32,
    /// The project's checks on the branch: `passed`, `failed`, … and a summary.
    #[serde(default)]
    pub checks_state: Option<String>,
    #[serde(default)]
    pub checks: Option<String>,
    /// The plan's `eval` numbers, exploratory.
    #[serde(default)]
    pub eval: Vec<EvalNumber>,
    /// The agent's attempt log (Markdown).
    #[serde(default)]
    pub log: Option<String>,
    #[serde(default)]
    pub idea_id: Option<String>,
    /// What became of it: `applied`, `kept` (approved, the branch kept to merge
    /// yourself), `discarded`, or null while it waits.
    #[serde(default)]
    pub review: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NightDeadEnd {
    pub title: String,
    pub why: String,
    #[serde(default)]
    pub attempt: u32,
    #[serde(default)]
    pub agent: Option<AgentKind>,
    /// Kept when it committed something (discard it to clean up).
    #[serde(default)]
    pub branch: Option<String>,
    #[serde(default)]
    pub log: Option<String>,
    #[serde(default)]
    pub idea_id: Option<String>,
    #[serde(default)]
    pub review: Option<String>,
}

/// Something an agent asked to do that the night refused (nobody was there).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NightRefusal {
    pub at_ms: i64,
    #[serde(default)]
    pub attempt: Option<u32>,
    #[serde(default)]
    pub agent: Option<AgentKind>,
    /// What it asked ("git push", "Write /etc/hosts").
    pub action: String,
    pub why: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct NightNotebook {
    /// Ranked by evidence, strongest first.
    #[serde(default)]
    pub leads: Vec<NightLead>,
    #[serde(default)]
    pub dead_ends: Vec<NightDeadEnd>,
    #[serde(default)]
    pub refused: Vec<NightRefusal>,
    /// How many requests the plan's rules allowed.
    #[serde(default)]
    pub allowed: u32,
    /// "3 leads, 5 dead ends".
    #[serde(default)]
    pub headline: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NightSummary {
    pub id: String,
    pub name: String,
    pub title: String,
    pub kind: NightKind,
    pub folder: String,
    pub machine: String,
    pub state: NightState,
    pub plan_sha256: Option<String>,
    pub locked_ms: Option<i64>,
    pub start_at_ms: Option<i64>,
    pub stop_at_ms: Option<i64>,
    pub started_ms: Option<i64>,
    pub finished_ms: Option<i64>,
    pub variants: Vec<NightVariant>,
    pub stages: Vec<NightStage>,
    pub flaky_tasks: u32,
    pub holdout_tasks: u32,
    pub report_result_id: Option<String>,
    pub notebook: Option<NightNotebook>,
    /// Why the run failed (state `failed`), or a note on a stopped run.
    #[serde(default)]
    pub error: Option<String>,
    /// Explore nights: each attempt and how far it got (empty for confirm nights).
    #[serde(default)]
    pub attempts: Vec<NightAttempt>,
}

/// `GET /v1/nights/{id}`: the summary plus the locked plan text.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NightDetail {
    #[serde(flatten)]
    pub summary: NightSummary,
    pub plan_yaml: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct NightList {
    pub nights: Vec<NightSummary>,
}

/// `POST /v1/nights/{id}/start` body (optional): when to start; now if left out.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct StartNight {
    #[serde(default)]
    pub at_ms: Option<i64>,
}

/// `POST /v1/nights/{id}/apply`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ApplyNight {
    pub variant: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AppliedNight {
    pub branch: String,
}

/// `POST /v1/nights/{id}/confirm` (explore → draft confirm plan).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConfirmLead {
    pub lead: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConfirmDraft {
    pub name: String,
    pub plan_yaml: String,
    /// Where it was written (`<folder>/.styrman/nights/<name>.yaml`).
    #[serde(default)]
    pub path: String,
}

/// `POST /v1/nights/{id}/leads/{lead}/{apply|discard}`: what happened, and the
/// night as it is now.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LeadResult {
    pub message: String,
    pub night: NightDetail,
}

/// What to do with a lead's branch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LeadAction {
    /// The own-branch apply: fast-forward the base when it's checked out and
    /// clean, else keep the branch; failing checks stop the first apply.
    Apply,
    Discard,
}

/// One task of `styr night check`'s dry run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DryRunTask {
    pub task: String,
    /// `ok`, `failed`, `crashed`, `timeout`, `missing`.
    pub outcome: String,
    #[serde(default)]
    pub metrics: serde_json::Map<String, serde_json::Value>,
    pub seconds: f64,
    /// The last lines the command printed, when it failed.
    #[serde(default)]
    pub output: Option<String>,
}

/// `styr night check`: what the plan says and how the dry run went.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NightCheck {
    pub id: String,
    pub name: String,
    pub kind: NightKind,
    pub plan_sha256: String,
    pub baseline: String,
    pub variants: Vec<String>,
    pub tasks: u32,
    pub holdout_tasks: u32,
    /// Problems that make the plan unusable as it stands (empty = fine).
    pub problems: Vec<String>,
    /// Things worth knowing that don't stop it.
    pub notes: Vec<String>,
    pub dry_run: Vec<DryRunTask>,
}

/// Requests under `ipc::Request::Night`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "night_op", rename_all = "snake_case")]
pub enum NightRequest {
    /// Validate `<folder>/.styrman/nights/<name>.yaml` and dry-run it on 3 tasks.
    Check {
        folder: String,
        name: String,
    },
    /// Lock the plan (by name in a folder, or a planned night by id).
    Lock {
        #[serde(default)]
        folder: Option<String>,
        name_or_id: String,
    },
    /// Lock (if needed) and start now or at `at_ms`.
    Start {
        #[serde(default)]
        folder: Option<String>,
        name_or_id: String,
        #[serde(default)]
        at_ms: Option<i64>,
        /// The starting agent's terminal wrapper, when called from a session.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        launch_id: Option<String>,
    },
    List {
        #[serde(default)]
        folder: Option<String>,
    },
    Get {
        id: String,
    },
    Stop {
        id: String,
    },
    /// The report's Markdown.
    Report {
        id: String,
    },
    Apply {
        id: String,
        variant: String,
    },
    /// Explore: write a draft confirm plan for a lead (0-based).
    Confirm {
        id: String,
        lead: u32,
    },
    /// Explore: apply or discard a lead's (or a dead end's) branch.
    Lead {
        id: String,
        lead: u32,
        action: LeadAction,
        /// A dead end's number instead of a lead's.
        #[serde(default)]
        dead_end: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "night_result", rename_all = "snake_case")]
pub enum NightResponse {
    Check {
        check: NightCheck,
    },
    Detail {
        detail: Box<NightDetail>,
    },
    List {
        nights: Vec<NightSummary>,
    },
    Report {
        markdown: String,
        result_id: Option<String>,
    },
    Applied {
        branch: String,
    },
    Confirmed {
        draft: ConfirmDraft,
    },
    Lead {
        result: Box<LeadResult>,
    },
}

/// A new plan to fill in (`styr night new`).
pub fn plan_template(kind: NightKind, name: &str) -> String {
    match kind {
        NightKind::Confirm => format!(
            r#"# Night run "{name}": a confirm night. Styrman runs the evaluation on the
# baseline and each variant overnight and reports which variants are better.
# Check it with `styr night check {name}`, start it with `styr night start {name}`.
kind: confirm
title: {name}
goal: Say in one line what should get better.
baseline: main                 # branch or commit
variants:                      # branches or commits to compare with the baseline
  - name: A
    ref: my-branch
evaluation:
  # Run in each checkout. {{tasks}} is a JSON Lines file of tasks, {{out}} where to write
  # one JSON line per task: {{"task": "t1", "metrics": {{"seconds": 4.2, "score": 1}}, "ok": true}}
  # Also {{seed}}, {{repeat}} and {{task}}.
  command: python eval/run.py --tasks {{tasks}} --out {{out}} --seed {{seed}}
  tasks: eval/tasks.jsonl
  holdout: {{ fraction: 0.3, seed: 7 }}   # judged only on these tasks
  repeats: 3
  seeds: [1, 2, 3]
  protected: [eval/]           # a variant that changes these is disqualified
  timeout_per_task: 300s
metrics:
  primary: {{ name: seconds, better: lower }}
  guardrails:
    - {{ name: score, better: higher, margin: 0.01 }}
alpha: 0.05
budget:
  stop_at: "07:30"             # stop here with a partial report
"#
        ),
        NightKind::Explore => format!(
            r#"# Night run "{name}": an explore night. Agents try things in parallel, each in
# its own worktree and branch; in the morning you get a lab notebook of leads
# (with evidence) and dead ends. Everything is exploratory: a lead is worth
# confirming, never a win. Check it with `styr night check {name}`, start it with
# `styr night start {name}`.
kind: explore
title: {name}
direction: Say what to try, and what a good lead would show.
agents: {{ claude: 2, codex: 1 }}   # how many attempts each agent makes
# ideas: [3, 7]                    # also try these ideas from `styr ideas` (one attempt each,
#                                  # by the agent the idea names)
# baseline: main                   # the branch attempts start from (default: the checked-out one)
# eval: python eval/quick.py       # run in each worktree at the end; numbers are exploratory
budget:
  per_agent_minutes: 60            # each attempt stops after this
  total_minutes: 240               # agent-minutes for the whole night
  max_agent_usage: 80%             # leave out (or stop) an agent past this much of its window
  stop_at: "07:30"                 # everything stops here; the notebook is written
unattended:                        # nobody is awake to press Allow
  allow: [inside_worktree, "cargo test", "cargo build"]
  also: workspace_rules            # your Always allow rules too
  otherwise: deny_and_log          # never wait; the notebook lists what was refused
# Writes outside an attempt's own worktree are always refused.
"#
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detail_flattens_and_keeps_nulls() {
        let d = NightDetail {
            summary: NightSummary {
                id: "01J".into(),
                name: "faster".into(),
                title: "Faster".into(),
                kind: NightKind::Confirm,
                folder: "/w".into(),
                machine: "studio".into(),
                state: NightState::Evaluating,
                plan_sha256: Some("9f".into()),
                locked_ms: Some(1),
                start_at_ms: None,
                stop_at_ms: None,
                started_ms: None,
                finished_ms: None,
                variants: vec![NightVariant {
                    name: "B".into(),
                    commit: Some("e4f5".into()),
                    state: "done".into(),
                    progress: 1.0,
                    tasks_done: 3,
                    tasks_total: 3,
                    verdict: Some(Verdict::NotBetter),
                    primary: None,
                    guardrails: vec![],
                    disqualified: None,
                }],
                stages: vec![],
                flaky_tasks: 0,
                holdout_tasks: 1,
                report_result_id: None,
                notebook: None,
                error: None,
                attempts: vec![],
            },
            plan_yaml: Some("kind: confirm".into()),
        };
        let v = serde_json::to_value(&d).unwrap();
        assert_eq!(v["state"], "evaluating");
        assert_eq!(v["plan_yaml"], "kind: confirm");
        assert!(v["finished_ms"].is_null());
        assert_eq!(v["variants"][0]["verdict"], "not_better");
        let back: NightDetail = serde_json::from_value(v).unwrap();
        assert_eq!(back, d);
    }

    #[test]
    fn an_explore_notebook_round_trips_with_every_key() {
        let lead = NightLead {
            title: "Cache tool schemas".into(),
            evidence: "2 commits · checks passed".into(),
            result_ids: vec!["r1".into()],
            branch: Some("night/wide/1-codex".into()),
            attempt: 0,
            agent: Some(AgentKind::Codex),
            session: Some("s1".into()),
            commits: 2,
            checks_state: Some("passed".into()),
            checks: Some("1 passed".into()),
            eval: vec![EvalNumber {
                name: "score".into(),
                value: 0.81,
                base: Some(0.77),
            }],
            log: Some("# Cache\nOutcome: lead".into()),
            idea_id: Some("i1".into()),
            review: None,
        };
        let nb = NightNotebook {
            leads: vec![lead],
            dead_ends: vec![NightDeadEnd {
                title: "Smaller model".into(),
                why: "score dropped".into(),
                attempt: 1,
                agent: Some(AgentKind::Claude),
                branch: None,
                log: None,
                idea_id: None,
                review: None,
            }],
            refused: vec![NightRefusal {
                at_ms: 5,
                attempt: Some(1),
                agent: Some(AgentKind::Claude),
                action: "git push".into(),
                why: "never at night".into(),
            }],
            allowed: 3,
            headline: "Night wide: 1 lead, 1 dead end, 1 action refused".into(),
        };
        let v = serde_json::to_value(&nb).unwrap();
        assert_eq!(v["leads"][0]["agent"], "codex");
        assert_eq!(v["leads"][0]["eval"][0]["base"], 0.77);
        assert!(v["leads"][0]["review"].is_null());
        assert_eq!(v["dead_ends"][0]["agent"], "claude");
        assert_eq!(v["refused"][0]["action"], "git push");
        assert_eq!(serde_json::from_value::<NightNotebook>(v).unwrap(), nb);
        // The design doc's minimal notebook still reads.
        let old: NightNotebook = serde_json::from_str(
            r#"{"leads": [{"title": "t", "evidence": "e", "result_ids": [], "branch": null}],
                "dead_ends": [{"title": "d", "why": "w"}]}"#,
        )
        .unwrap();
        assert_eq!(old.leads[0].commits, 0);
        assert!(old.refused.is_empty());
        let r = NightRequest::Lead {
            id: "n".into(),
            lead: 0,
            action: LeadAction::Discard,
            dead_end: true,
        };
        let s = serde_json::to_string(&r).unwrap();
        assert!(s.contains(r#""action":"discard""#), "{s}");
        assert_eq!(serde_json::from_str::<NightRequest>(&s).unwrap(), r);
    }

    #[test]
    fn requests_round_trip() {
        #[derive(Debug, PartialEq, Deserialize)]
        #[serde(tag = "night_op", rename_all = "snake_case")]
        enum LegacyRequest {
            Start {
                folder: Option<String>,
                name_or_id: String,
                at_ms: Option<i64>,
            },
        }

        let r = NightRequest::Start {
            folder: Some("/w".into()),
            name_or_id: "faster".into(),
            at_ms: None,
            launch_id: Some("wrapper".into()),
        };
        let s = serde_json::to_string(&r).unwrap();
        assert!(s.contains(r#""night_op":"start""#));
        assert_eq!(serde_json::from_str::<NightRequest>(&s).unwrap(), r);
        assert_eq!(
            serde_json::from_str::<LegacyRequest>(&s).unwrap(),
            LegacyRequest::Start {
                folder: Some("/w".into()),
                name_or_id: "faster".into(),
                at_ms: None,
            }
        );
    }
}
