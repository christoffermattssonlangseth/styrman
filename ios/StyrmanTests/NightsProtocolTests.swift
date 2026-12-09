import Foundation
import Testing
@testable import Styrman

struct NightsProtocolTests {
    /// Exact JSON shape from docs/night-runs.md.
    private static let docConfirmJSON = """
    {
      "id": "01JNIGHT001", "name": "faster-agent", "title": "Faster agent, not worse",
      "kind": "confirm", "folder": "/Users/me/work/harbor", "machine": "studio",
      "state": "evaluating",
      "plan_sha256": "9f2c8b14e7d0a312", "locked_ms": 1765123200000,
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
      "plan_yaml": "kind: confirm\\ntitle: Faster agent, not worse\\n"
    }
    """

    @Test func decodesDocConfirmDetailAndSummary() throws {
        let data = Data(Self.docConfirmJSON.utf8)
        let detail = try NightsJSON.decoder.decode(NightDetail.self, from: data)
        #expect(detail.id == "01JNIGHT001")
        #expect(detail.name == "faster-agent")
        #expect(detail.kind == .confirm)
        #expect(detail.state == .evaluating)
        #expect(detail.folderName == "harbor")
        #expect(detail.shortFingerprint == "9f2c8b14e7d0")
        #expect(detail.planYaml?.contains("kind: confirm") == true)
        #expect(detail.flakyTasks == 12)
        #expect(detail.holdoutTasks == 360)

        #expect(detail.variants.count == 3)
        let baseline = detail.variants[0]
        #expect(baseline.isBaseline)
        #expect(baseline.tasksDone == 744)
        #expect(baseline.tasksTotal == 1200)
        #expect(baseline.guardrails.isEmpty)

        let b = detail.variants[1]
        #expect(b.verdict == .better)
        #expect(b.primary?.metric == "seconds")
        #expect(b.primary?.delta == -9.4)
        #expect(b.primary?.ciLow == -11.0)
        #expect(b.primary?.ciHigh == -7.9)
        #expect(b.primary?.relative == -0.23)
        #expect(b.guardrails.count == 1)
        #expect(b.guardrails[0].ok == true)
        #expect(b.guardrails[0].margin == 0.01)

        let c = detail.variants[2]
        #expect(c.isDisqualified)
        #expect(c.disqualified == "changed eval/score.py")

        #expect(detail.stages.count == 3)
        #expect(detail.stages[0].isDone)
        #expect(detail.stages[1].isRunning)
        #expect(!detail.stages[2].isDone && !detail.stages[2].isRunning)

        #expect(detail.summary.headlineVerdict == "B wins")

        // List wrapper also decodes cleanly.
        let listData = Data("{\"nights\": [\(Self.docConfirmJSON)]}".utf8)
        let list = try NightsJSON.decoder.decode(NightList.self, from: listData)
        #expect(list.nights.count == 1)
        #expect(list.nights[0].id == "01JNIGHT001")
    }

    @Test func decodesExploreNotebookAndNeverCallsItAWin() throws {
        let json = """
        {
          "id": "01JEXPLORE", "name": "prompt-ideas", "title": "Explore faster tool loops",
          "kind": "explore", "folder": "/Users/me/work/harbor", "machine": "studio",
          "state": "reported",
          "variants": [],
          "stages": [],
          "notebook": {
            "leads": [
              {"title": "Cache tool schemas", "evidence": "Cut prompt tokens by 18% on 20 sample tasks (exploratory).",
               "result_ids": ["res-001"], "branch": "night/prompt-ideas/lead-1"}
            ],
            "dead_ends": [
              {"title": "Smaller model for edits", "why": "score dropped 6 points"}
            ]
          }
        }
        """
        let detail = try NightsJSON.decoder.decode(NightDetail.self, from: Data(json.utf8))
        #expect(detail.kind == .explore)
        #expect(detail.notebook?.leads.count == 1)
        #expect(detail.notebook?.leads[0].resultIds == ["res-001"])
        #expect(detail.notebook?.leads[0].branch == "night/prompt-ideas/lead-1")
        #expect(detail.notebook?.deadEnds.count == 1)
        #expect(detail.notebook?.deadEnds[0].why == "score dropped 6 points")
        #expect(detail.winningVariants.isEmpty)
        #expect(detail.summary.headlineVerdict == "1 lead, 1 dead end (exploratory)")
        #expect(detail.attempts.isEmpty)
        #expect(detail.notebook?.refused.isEmpty == true)
    }

    /// The shape styrd sends for an explore night (styr-core `NightSummary` with
    /// `attempts`, and the full notebook), and what lead actions answer.
    @Test func decodesExploreAttemptsNotebookAndLeadResult() throws {
        let night = """
        {
          "id": "01JEXPLORE", "name": "wide", "title": "Wide", "kind": "explore",
          "folder": "/w/r", "machine": "mac", "state": "building",
          "plan_sha256": "abc", "locked_ms": 1, "start_at_ms": null, "stop_at_ms": 9,
          "started_ms": 2, "finished_ms": null, "variants": [],
          "stages": [{"name": "explore", "started_ms": 2, "finished_ms": null},
                     {"name": "notebook", "started_ms": null, "finished_ms": null}],
          "flaky_tasks": 0, "holdout_tasks": 0, "report_result_id": null, "notebook": null,
          "error": null,
          "attempts": [
            {"index": 0, "agent": "codex", "title": "Cache tool schemas", "idea_id": "i1",
             "idea_number": 1, "session": "s1", "branch": "night/wide/1-codex", "state": "running",
             "started_ms": 2, "finished_ms": null, "minutes": 20, "progress": 0.25,
             "note": null, "outcome": null},
            {"index": 1, "agent": "claude", "title": "Make it faster.", "idea_id": null,
             "idea_number": null, "session": null, "branch": null, "state": "skipped",
             "started_ms": null, "finished_ms": null, "minutes": 20, "progress": 0.0,
             "note": "skipped: claude near its limit (5h 93%)", "outcome": "dead_end"}
          ],
          "plan_yaml": "kind: explore\\n"
        }
        """
        let detail = try NightsJSON.decoder.decode(NightDetail.self, from: Data(night.utf8))
        #expect(detail.attempts.count == 2)
        #expect(detail.attempts[0].agent == .codex)
        #expect(detail.attempts[0].ideaNumber == 1)
        #expect(detail.attempts[0].isRunning)
        #expect(detail.attempts[0].progress == 0.25)
        #expect(detail.attempts[1].outcomeLabel == "dead end")
        #expect(detail.summary.attempts == detail.attempts)
        #expect(detail.summary.headlineVerdict == "1 of 2 attempts running")

        let notebook = """
        {
          "leads": [{"title": "Cache tool schemas", "evidence": "2 commits · checks passed",
                     "result_ids": ["r1"], "branch": "night/wide/1-codex", "attempt": 0,
                     "agent": "codex", "session": "s1", "commits": 2, "checks_state": "passed",
                     "checks": "1 passed", "eval": [{"name": "score", "value": 0.81, "base": 0.77}],
                     "log": "# Cache\\nOutcome: lead", "idea_id": "i1", "review": null}],
          "dead_ends": [{"title": "Smaller model", "why": "score dropped", "attempt": 1,
                         "agent": "claude", "branch": null, "log": null, "idea_id": null, "review": null}],
          "refused": [{"at_ms": 5, "attempt": 1, "agent": "claude", "action": "git push",
                       "why": "never at night"}],
          "allowed": 3,
          "headline": "Night wide: 1 lead, 1 dead end, 1 action refused"
        }
        """
        let nb = try NightsJSON.decoder.decode(NightNotebook.self, from: Data(notebook.utf8))
        #expect(nb.leads[0].eval == [NightEvalNumber(name: "score", value: 0.81, base: 0.77)])
        #expect(nb.leads[0].checksState == "passed")
        #expect(nb.leads[0].commits == 2)
        #expect(nb.leads[0].agent == .codex)
        #expect(nb.leads[0].ideaId == "i1")
        #expect(nb.deadEnds[0].attempt == 1)
        #expect(nb.refused[0].action == "git push")
        #expect(nb.allowed == 3)
        #expect(nb.headline.hasPrefix("Night wide"))
        for text in [nb.headline, nb.leads[0].evidence] {
            #expect(!text.lowercased().contains("win"))
            #expect(!text.lowercased().contains("better"))
        }

        let result = """
        {"message": "Applied night/wide/1-codex onto main.", "night": \(night)}
        """
        let r = try NightsJSON.decoder.decode(NightLeadResult.self, from: Data(result.utf8))
        #expect(r.message.hasPrefix("Applied"))
        #expect(r.night.id == "01JEXPLORE")
        #expect(NightLeadAction.discard.rawValue == "discard")
    }

    @MainActor @Test func theFixtureExploreNightDecodesWithAttemptsAndNotebook() {
        let explore = DaemonConnection.fixtureNights[2]
        #expect(explore.kind == .explore)
        #expect(explore.attempts.count == 4)
        #expect(explore.notebook?.leads.count == 2)
        #expect(explore.notebook?.refused.count == 1)
    }

    @Test func encodesAndDecodesActionPayloads() throws {
        let applyReq = try NightsJSON.encoder.encode(NightApplyRequest(variant: "B"))
        let applyObj = try JSONSerialization.jsonObject(with: applyReq) as? [String: String]
        #expect(applyObj == ["variant": "B"])

        let applyResp = try NightsJSON.decoder.decode(
            NightApplyResponse.self,
            from: Data("{\"branch\": \"night/faster-agent/apply-B\"}".utf8)
        )
        #expect(applyResp.branch == "night/faster-agent/apply-B")

        let confirmReq = try NightsJSON.encoder.encode(NightConfirmRequest(lead: 0))
        let confirmObj = try JSONSerialization.jsonObject(with: confirmReq) as? [String: Int]
        #expect(confirmObj == ["lead": 0])

        let confirmResp = try NightsJSON.decoder.decode(
            NightConfirmResponse.self,
            from: Data("{\"name\": \"confirm-cache-tool-schemas\", \"plan_yaml\": \"kind: confirm\\n\"}".utf8)
        )
        #expect(confirmResp.name == "confirm-cache-tool-schemas")
        #expect(confirmResp.planYaml == "kind: confirm\n")
        #expect(confirmResp.path == nil)
        let withPath = try NightsJSON.decoder.decode(
            NightConfirmResponse.self,
            from: Data(#"{"name": "wide-lead-1", "plan_yaml": "kind: confirm\n", "path": "/w/r/.styrman/nights/wide-lead-1.yaml"}"#.utf8)
        )
        #expect(withPath.path == "/w/r/.styrman/nights/wide-lead-1.yaml")
    }
}
