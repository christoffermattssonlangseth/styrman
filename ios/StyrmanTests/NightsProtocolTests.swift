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
        #expect(detail.summary.headlineVerdict == "1 lead (exploratory)")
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
    }
}
