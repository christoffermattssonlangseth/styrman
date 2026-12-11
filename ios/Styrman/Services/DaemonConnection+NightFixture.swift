#if DEBUG
import Foundation

@MainActor
extension DaemonConnection {
    /// Deterministic Night runs fixture decoded from docs/night-runs.md JSON shapes:
    /// 1) evaluating confirm run (tonight view), 2) reported confirm run (morning verdict),
    /// 3) explore run with leads and dead ends (lab notebook).
    static let fixtureNights: [NightDetail] = {
        let evaluatingJSON = """
        {
          "id": "01JNIGHT001", "name": "faster-agent", "title": "Faster agent, not worse",
          "kind": "confirm", "folder": "/Users/me/work/harbor", "machine": "studio",
          "state": "evaluating",
          "plan_sha256": "9f2c8b14e7d0a312c8e14a", "locked_ms": 1765123200000,
          "start_at_ms": 1765126800000, "stop_at_ms": 1765175400000,
          "started_ms": 1765126805000, "finished_ms": null,
          "variants": [
            {"name": "baseline", "commit": "a1b2c3d", "state": "evaluating", "progress": 0.62,
             "tasks_done": 744, "tasks_total": 1200, "verdict": null, "disqualified": null},
            {"name": "B", "commit": "e4f5a6b", "state": "done", "progress": 1.0,
             "tasks_done": 1200, "tasks_total": 1200,
             "verdict": "better",
             "primary": {"metric": "seconds", "delta": -9.4, "ci_low": -11.0, "ci_high": -7.9, "relative": -0.23},
             "guardrails": [{"metric": "score", "delta": -0.004, "ci_low": -0.008, "ci_high": 0.001,
                             "margin": 0.01, "ok": true}],
             "disqualified": null},
            {"name": "C", "commit": "c7d8e9f", "state": "disqualified", "progress": 0.0,
             "tasks_done": 0, "tasks_total": 1200, "verdict": "disqualified",
             "disqualified": "changed eval/score.py"}
          ],
          "stages": [
            {"name": "build", "started_ms": 1765126805000, "finished_ms": 1765130000000},
            {"name": "evaluate", "started_ms": 1765130000000, "finished_ms": null},
            {"name": "analyse", "started_ms": null, "finished_ms": null}
          ],
          "flaky_tasks": 12, "holdout_tasks": 360,
          "report_result_id": null,
          "notebook": null,
          "plan_yaml": "kind: confirm\\ntitle: Faster agent, not worse\\nbaseline: main\\nvariants:\\n  - name: A\\n    ref: exp/cache-prompts\\n  - name: B\\n    ref: exp/smaller-model-for-tools\\n  - name: C\\n    brief: Batch the file reads.\\nevaluation:\\n  command: python eval/run.py --tasks {tasks} --out {out}\\n  tasks: eval/tasks.jsonl\\n  holdout: { fraction: 0.3, seed: 7 }\\n  repeats: 3\\nmetrics:\\n  primary: { name: seconds, better: lower }\\n  guardrails:\\n    - { name: score, better: higher, margin: 0.01 }\\nbudget:\\n  stop_at: \\"07:30\\"\\nstart_at: \\"18:00\\""
        }
        """

        let reportedJSON = """
        {
          "id": "01JNIGHT002", "name": "cache-prompt-confirm", "title": "Prompt cache & tool batching",
          "kind": "confirm", "folder": "/Users/me/work/harbor", "machine": "studio",
          "state": "reported",
          "plan_sha256": "4a91e02f1b7c88d0", "locked_ms": 1765036800000,
          "start_at_ms": 1765040400000, "stop_at_ms": 1765089000000,
          "started_ms": 1765040402000, "finished_ms": 1765081200000,
          "variants": [
            {"name": "baseline", "commit": "a1b2c3d", "state": "done", "progress": 1.0,
             "tasks_done": 1200, "tasks_total": 1200, "verdict": null, "disqualified": null},
            {"name": "B", "commit": "e4f5a6b", "state": "done", "progress": 1.0,
             "tasks_done": 1200, "tasks_total": 1200,
             "verdict": "better",
             "primary": {"metric": "seconds", "delta": -9.4, "ci_low": -11.0, "ci_high": -7.9, "relative": -0.23},
             "guardrails": [{"metric": "score", "delta": -0.004, "ci_low": -0.008, "ci_high": 0.001,
                             "margin": 0.01, "ok": true}],
             "disqualified": null},
            {"name": "A", "commit": "f9a1b2c", "state": "done", "progress": 1.0,
             "tasks_done": 1200, "tasks_total": 1200,
             "verdict": "not_better",
             "primary": {"metric": "seconds", "delta": -1.1, "ci_low": -2.8, "ci_high": 0.6, "relative": -0.03},
             "guardrails": [{"metric": "score", "delta": 0.001, "ci_low": -0.004, "ci_high": 0.006,
                             "margin": 0.01, "ok": true}],
             "disqualified": null},
            {"name": "C", "commit": "c7d8e9f", "state": "disqualified", "progress": 0.0,
             "tasks_done": 0, "tasks_total": 1200, "verdict": "disqualified",
             "disqualified": "changed eval/score.py"}
          ],
          "stages": [
            {"name": "build", "started_ms": 1765040402000, "finished_ms": 1765043600000},
            {"name": "evaluate", "started_ms": 1765043600000, "finished_ms": 1765079000000},
            {"name": "analyse", "started_ms": 1765079000000, "finished_ms": 1765081200000}
          ],
          "flaky_tasks": 12, "holdout_tasks": 360,
          "report_result_id": "res-night-report-002",
          "notebook": null,
          "plan_yaml": "kind: confirm\\ntitle: Prompt cache & tool batching\\nbaseline: main\\n"
        }
        """

        let exploreJSON = """
        {
          "id": "01JNIGHT003", "name": "tool-loops", "title": "Explore faster tool loops",
          "kind": "explore", "folder": "/Users/me/work/beacon", "machine": "studio",
          "state": "reported",
          "plan_sha256": "7c04d9aa3312ef01", "locked_ms": 1764950400000,
          "start_at_ms": 1764954000000, "stop_at_ms": 1765002600000,
          "started_ms": 1764954010000, "finished_ms": 1764998000000,
          "variants": [],
          "stages": [
            {"name": "explore", "started_ms": 1764954010000, "finished_ms": 1764995000000},
            {"name": "notebook", "started_ms": 1764995000000, "finished_ms": 1764998000000}
          ],
          "flaky_tasks": 0, "holdout_tasks": 0,
          "report_result_id": "res-notebook-003",
          "attempts": [
            {"index": 0, "agent": "codex", "title": "Cache tool schemas", "idea_id": "i9", "idea_number": 2,
             "session": "s-a1", "branch": "night/tool-loops/1-codex", "state": "done",
             "started_ms": 1764954010000, "finished_ms": 1764957000000, "minutes": 60, "progress": 1.0,
             "outcome": "lead"},
            {"index": 1, "agent": "claude", "title": "Batch consecutive file reads",
             "session": "s-a2", "branch": "night/tool-loops/2-claude", "state": "done",
             "started_ms": 1764954010000, "finished_ms": 1764957600000, "minutes": 60, "progress": 1.0,
             "outcome": "lead"},
            {"index": 2, "agent": "claude", "title": "Smaller model for edits",
             "session": "s-a3", "state": "stopped",
             "started_ms": 1764954010000, "finished_ms": 1764957610000, "minutes": 60, "progress": 1.0,
             "note": "stopped: its 60 minutes were up", "outcome": "dead_end"},
            {"index": 3, "agent": "codex", "title": "Make tool loops faster", "state": "skipped",
             "minutes": 60, "progress": 0.0, "note": "skipped: codex near its limit (5h 93%)"}
          ],
          "notebook": {
            "headline": "Night tool-loops: 2 leads, 2 dead ends, 1 action refused",
            "allowed": 14,
            "leads": [
              {"title": "Cache tool schemas", "evidence": "2 commits · checks passed · log: prompt tokens down 18% on 24 sample tasks · eval score 0.81 (base 0.77), exploratory",
               "result_ids": ["res-lead-01", "res-lead-02"], "branch": "night/tool-loops/1-codex",
               "attempt": 0, "agent": "codex", "session": "s-a1", "commits": 2,
               "checks_state": "passed", "checks": "cargo test passed",
               "eval": [{"name": "score", "value": 0.81, "base": 0.77}, {"name": "seconds", "value": 41.2, "base": 45.4}],
               "log": "# Cache tool schemas\\n\\nTried: keep the tool schemas in a cached prefix.\\n\\nOutcome: lead, prompt tokens down on every sample task.",
               "idea_id": "i9"},
              {"title": "Batch consecutive file reads", "evidence": "1 commit · checks passed · log: round-trips 6 → 2 on multi-file refactors",
               "result_ids": ["res-lead-03"], "branch": "night/tool-loops/2-claude",
               "attempt": 1, "agent": "claude", "session": "s-a2", "commits": 1, "checks_state": "passed"}
            ],
            "dead_ends": [
              {"title": "Smaller model for edits", "why": "score dropped 6 points on multi-file diffs", "attempt": 2, "agent": "claude"},
              {"title": "Make tool loops faster", "why": "skipped: codex near its limit (5h 93%)", "attempt": 3, "agent": "codex"}
            ],
            "refused": [
              {"at_ms": 1764955000000, "attempt": 1, "agent": "claude", "action": "git push origin HEAD", "why": "never at night"}
            ]
          },
          "plan_yaml": "kind: explore\\ntitle: Explore faster tool loops\\ndirection: Make tool loops faster without losing edit quality.\\nagents: { claude: 2, codex: 1 }\\nideas: [2]\\nbudget:\\n  per_agent_minutes: 60\\n  stop_at: \\"07:30\\"\\nunattended:\\n  allow: [inside_worktree, \\"cargo test\\"]\\n  also: workspace_rules\\n  otherwise: deny_and_log"
        }
        """

        return [evaluatingJSON, reportedJSON, exploreJSON].map {
            try! NightsJSON.decoder.decode(NightDetail.self, from: Data($0.utf8))
        }
    }()
}
#endif
