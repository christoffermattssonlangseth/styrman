import Foundation
import Testing
@testable import Styrman

@Suite struct UsageReportTests {
    private func decodeServer(_ json: String) throws -> ServerMsg {
        try JSONDecoder().decode(ServerMsg.self, from: Data(json.utf8))
    }

    private func encodeClient(_ msg: ClientMsg) throws -> [String: Any] {
        let data = try JSONEncoder().encode(msg)
        return try JSONSerialization.jsonObject(with: data) as! [String: Any]
    }

    private let reportJSON = """
    {"type":"usage_report","report":{
      "days":[
        {"date":"2026-12-10","usage":{"tokens":{"input":1000,"output":200,"cache_read":0,"cache_write":0},"estimated_usd":1.2}},
        {"date":"2026-12-11","usage":{"tokens":{"input":5000000,"output":0,"cache_read":0,"cache_write":0},"estimated_usd":3.0,"has_unpriced_models":true}}
      ],
      "models":[{"model":"claude-opus","usage":{"tokens":{"input":1,"output":1,"cache_read":0,"cache_write":0},"estimated_usd":4.2}},
                {"model":null,"usage":{"tokens":{"input":7,"output":0,"cache_read":0,"cache_write":0}}}],
      "today":[{"session":"s1","agent":"claude","model":"claude-opus","title":"Fix the parser",
                "usage":{"tokens":{"input":1,"output":1,"cache_read":0,"cache_write":0},"estimated_usd":3.0},
                "routing_reason":"design work"}],
      "week":[{"session":"s2","agent":"codex","usage":{"tokens":{"input":1,"output":1,"cache_read":0,"cache_write":0},"estimated_usd":0.004}},
              {"bad":true}]
    }}
    """

    @Test func usageReportDecodesDaysModelsAndSessions() throws {
        guard case .usageReport(let report) = try decodeServer(reportJSON) else {
            Issue.record("expected .usageReport"); return
        }
        #expect(report.days.count == 2)
        #expect(report.days[1].usage.hasUnpricedModels)
        #expect(report.days[0].usage.input == 1000)
        #expect(report.models.count == 2)
        #expect(report.models[1].name == "Unknown model")
        #expect(report.models[1].usage.estimatedUsd == nil)
        #expect(report.today[0].routingReason == "design work")
        // A row this app cannot read is skipped, not a failure.
        #expect(report.week.count == 1)
        #expect(report.week[0].routingReason == nil)
        #expect(report.week[0].title == nil)
    }

    @Test func summaryTotalsAndBarScale() throws {
        guard case .usageReport(let report) = try decodeServer(reportJSON) else { return }
        let summary = UsageReportSummary(report)
        #expect(abs(summary.totalUsd - 4.2) < 1e-9)
        #expect(summary.todayUsd == 3.0)
        #expect(summary.partial)
        #expect(summary.fraction(report.days[1]) == 1)
        #expect(abs(summary.fraction(report.days[0]) - 0.4) < 1e-9)
        // An empty report never divides by zero.
        let empty = UsageReportSummary(UsageReport())
        #expect(empty.maxDayUsd > 0 && empty.totalUsd == 0)
    }

    @Test func costLabelsAreQuietAndSayEstimate() {
        #expect(TokenUsage(estimatedUsd: 1.2).estimateLabel == "≈ $1.20")
        #expect(TokenUsage(estimatedUsd: 0.004).estimateLabel == "≈ <$0.01")
        #expect(TokenUsage(estimatedUsd: 123.4).estimateLabel == "≈ $123")
        #expect(TokenUsage(estimatedUsd: 2, hasUnpricedModels: true).estimateLabel == "≈ $2.00+")
        // Nothing priced: no label rather than a misleading $0.
        #expect(TokenUsage(input: 5).estimateLabel == nil)
        #expect(CostFormat.tokens(999) == "999")
        #expect(CostFormat.tokens(12_300) == "12.3k")
        #expect(CostFormat.tokens(4_500_000) == "4.5M")
    }

    @Test func dayLabelUsesTheDateText() {
        let day = DayUsage(date: "2026-12-11", usage: TokenUsage())
        #expect(day.shortLabel == "Fri 11")
    }

    @Test func sessionSummaryCarriesTokenUsageWhenPresent() throws {
        func summary(_ extra: String) throws -> SessionSummary {
            let json = """
            {"id":"s","agent":"claude","native_id":"n","shared":true,"status":"working",
             "created_ms":1,"updated_ms":2,"last_seq":3\(extra)}
            """
            return try JSONDecoder().decode(SessionSummary.self, from: Data(json.utf8))
        }
        #expect(try summary("").tokenUsage == nil)
        let with = try summary(#","token_usage":{"tokens":{"input":10,"output":5,"cache_read":0,"cache_write":0},"estimated_usd":1.2}"#)
        #expect(with.tokenUsage?.estimateLabel == "≈ $1.20")
        // Garbled usage never breaks the session row.
        #expect(try summary(#","token_usage":"nope""#).tokenUsage == nil)
    }

    @Test func routingDecodesRulesAndBias() throws {
        let json = """
        {"type":"routing","routing":{"bias":"strong","rules":[
          {"kind":"hands_on_code","agent":"codex","model":"gpt-5","effort":"high","overridden":true},
          {"kind":"drive","agent":"claude","model":"opus","effort":"medium"},
          {"kind":"classify_route","agent":"claude"}
        ]}}
        """
        guard case .routing(let view) = try decodeServer(json) else {
            Issue.record("expected .routing"); return
        }
        #expect(view.bias == .strong)
        #expect(view.rules.count == 3)
        #expect(view.rules[0].kind.label == "Hands-on code")
        #expect(view.rules[0].choiceLabel == "gpt-5, high effort")
        #expect(view.rules[0].overridden)
        #expect(!view.rules[1].overridden)
        #expect(view.rules[2].choiceLabel == "default model")
        #expect(view.hasOverrides)
        #expect(WorkKind(rawValue: "future_kind").label == "Future Kind")
    }

    @Test func routingMessagesEncodeAsTheDaemonExpects() throws {
        let get = try encodeClient(.getUsageReport(tzOffsetMinutes: 120))
        #expect(get["type"] as? String == "get_usage_report")
        #expect(get["tz_offset_minutes"] as? Int == 120)
        #expect(try encodeClient(.getRouting)["type"] as? String == "get_routing")
        #expect(try encodeClient(.resetRouting)["type"] as? String == "reset_routing")
        let bias = try encodeClient(.setRoutingBias(.balanced))
        #expect(bias["type"] as? String == "set_routing_bias")
        #expect(bias["bias"] as? String == "balanced")
        let rule = try encodeClient(.setRoutingRule(kind: WorkKind(rawValue: "plan_design"), agent: .claude,
                                                    model: "opus", effort: "high"))
        #expect(rule["type"] as? String == "set_routing_rule")
        #expect(rule["kind"] as? String == "plan_design")
        #expect(rule["agent"] as? String == "claude")
        #expect(rule["model"] as? String == "opus")
        #expect(rule["effort"] as? String == "high")
    }

    @Test func draftSpellsDefaultsAndDropsEffortsTheAgentLacks() {
        let row = RoutingRow(kind: WorkKind(rawValue: "drive"), agent: .claude, model: nil, effort: "max", overridden: false)
        var draft = RoutingDraft(row: row)
        #expect(draft.wireModel == "default")
        #expect(draft.wireEffort == "max")
        draft.model = "  opus "
        #expect(draft.wireModel == "opus")
        // Codex has no "max": the choice goes back to the default.
        draft.changeAgent(.codex)
        #expect(draft.effort == nil)
        #expect(draft.wireEffort == "default")
        draft.effort = "xhigh"
        draft.changeAgent(.claude)
        #expect(draft.effort == "xhigh")
        #expect(!RoutingDraft.efforts(.antigravity).contains("max"))
    }
}
