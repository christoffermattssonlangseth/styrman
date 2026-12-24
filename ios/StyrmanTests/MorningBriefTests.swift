import Foundation
import Testing
@testable import Styrman

@MainActor
struct MorningBriefTests {
    @Test func protocolEncodesRequestsAndDecodesTheBrief() throws {
        let ask = try JSONSerialization.jsonObject(with: JSONEncoder().encode(ClientMsg.getMorningBrief())) as? [String: Any]
        #expect(ask?["type"] as? String == "get_morning_brief")
        #expect(ask?["since_ms"] == nil)
        let seen = try JSONSerialization.jsonObject(with: JSONEncoder().encode(ClientMsg.markBriefSeen())) as? [String: Any]
        #expect(seen?["type"] as? String == "mark_brief_seen")
        #expect(seen?["shift"] == nil)
        // The night shift goals shown are named, so only they count as looked at.
        let shown = try JSONSerialization.jsonObject(with: JSONEncoder().encode(ClientMsg.markBriefSeen(shift: ["g1"]))) as? [String: Any]
        #expect(shown?["shift"] as? [String] == ["g1"])

        let json = """
        {"type": "morning_brief", "brief": {
          "since_ms": 1000, "until_ms": 58600000,
          "worked": [{"session": "s1", "agent": "codex", "folder": "styrman", "turns": 3,
                      "outcome": "All tests pass.", "files": ["src/a.rs"], "running": false, "last_ms": 5000}],
          "waiting": [{"kind": "approval", "session": "s2", "title": "styrman · Fix", "detail": "Run cargo test", "since_ms": 2000},
                      {"kind": "something_new", "title": "x", "since_ms": 3000}],
          "broke": [{"kind": "agent_check", "title": "Codex 0.9 check failed", "at_ms": 4000}]
        }}
        """
        guard case .morningBrief(let b) = try JSONDecoder().decode(ServerMsg.self, from: Data(json.utf8)) else {
            Issue.record("expected .morningBrief")
            return
        }
        #expect(b.worked.first?.summary == "3 turns · 1 file · ended")
        #expect(b.worked.first?.title == nil)
        #expect(b.waiting.count == 2)
        #expect(b.waiting[1].symbol == "hand.raised")
        #expect(b.broke.first?.symbol == "arrow.triangle.2.circlepath")
        #expect(b.mail.isEmpty)
        #expect(b.headline == "1 session worked, 2 waiting for you, 1 broke")
        #expect(MorningBrief.span(ms: b.untilMs - b.sinceMs) == "the last 16 hours")
    }

    @Test func mailRowsFollowDaemonOrder() throws {
        let json = """
        {"type": "morning_brief", "brief": {
          "since_ms": 1000, "until_ms": 5000,
          "mail": [
            {"account": "gmail:me+work@example.test", "from_name": "Sofia", "from_address": "sofia@example.test",
             "subject": "[Review](https://example.test)", "received_ms": 2000, "id": "z/#?%"},
            {"account": "outlook:me@example.test", "from_name": "", "from_address": "alex@example.test",
             "subject": "Follow up", "received_ms": 4000, "id": "a"}
          ]
        }}
        """
        guard case .morningBrief(let brief) = try JSONDecoder().decode(ServerMsg.self, from: Data(json.utf8)) else {
            Issue.record("expected .morningBrief")
            return
        }
        #expect(brief.mail.map(\.id) == ["z/#?%", "a"])
        #expect(brief.mail.map(\.receivedMs) == [2000, 4000])
        #expect(brief.mail.map(\.sender) == ["Sofia", "alex@example.test"])
        #expect(brief.mail.map(\.mailbox) == ["me+work@example.test", "me@example.test"])
        #expect(brief.mail.first?.subject == "[Review](https://example.test)")
        #expect(brief.mail.first?.gmailURL?.absoluteString
                == "https://mail.google.com/mail/u/?authuser=me%2Bwork%40example.test#all/z%2F%23%3F%25")
        #expect(brief.mail.last?.gmailURL == nil)
        #expect(!brief.isEmpty)
        #expect(brief.headline == "2 emails need you")
    }

    @Test func nightsJoinTheBriefAndItsHeadline() throws {
        let json = """
        {"type": "morning_brief", "brief": {
          "since_ms": 1000, "until_ms": 2000, "worked": [], "waiting": [], "broke": [],
          "nights": [{"id": "n1", "name": "wide", "title": "Wide", "kind": "explore",
                      "state": "reported", "headline": "Night wide: 3 leads, 5 dead ends",
                      "result_id": "r1", "finished_ms": 1500}]
        }}
        """
        guard case .morningBrief(let b) = try JSONDecoder().decode(ServerMsg.self, from: Data(json.utf8)) else {
            Issue.record("expected .morningBrief")
            return
        }
        #expect(b.nights.first?.resultId == "r1")
        #expect(!b.isEmpty)
        #expect(b.headline == "Night wide: 3 leads, 5 dead ends")
    }

    @Test func nightShiftGoalsDecodeAndJoinTheHeadline() throws {
        let json = """
        {"type": "morning_brief", "brief": {
          "since_ms": 1000, "until_ms": 2000, "worked": [], "waiting": [], "broke": [],
          "shift": [{"id": "g1", "goal": "Fix the upload test", "state": "done",
                     "report": "Checks pass", "finished_ms": 1500},
                    {"id": "g2", "goal": "Next one", "state": "running"}]
        }}
        """
        guard case .morningBrief(let b) = try JSONDecoder().decode(ServerMsg.self, from: Data(json.utf8)) else {
            Issue.record("expected .morningBrief")
            return
        }
        #expect(b.shift.first?.report == "Checks pass")
        #expect(!b.isEmpty)
        #expect(b.headline == "Night shift: 1 done, 1 running")
    }

    @Test func aTriedIdeaSaysSo() throws {
        let r = try JSONDecoder().decode(
            RemoteIdea.self,
            from: Data(#"{"id": "i", "folder": "/w", "text": "t", "created_ms": 1, "tried": "tried 9 Dec, branch ready"}"#.utf8)
        )
        #expect(r.tried == "tried 9 Dec, branch ready")
        let plain = try JSONSerialization.jsonObject(
            with: JSONEncoder().encode(RemoteIdea(id: "i", folder: "/w", text: "t", createdMs: 1))
        ) as? [String: Any]
        #expect(plain?["tried"] == nil)
    }

    @Test func headlineAndSpanRead() {
        #expect(MorningBrief.headline(worked: 0, waiting: 0, broke: 0) == "All quiet")
        #expect(MorningBrief.headline(worked: 4, waiting: 0, broke: 1) == "4 sessions worked, 1 broke")
        #expect(MorningBrief.span(ms: 25 * 60_000) == "the last 25 minutes")
        #expect(MorningBrief.span(ms: 72 * 3_600_000) == "the last 3 days")
    }

    @Test func demoMacAnswersWithABrief() {
        let demo = DemoConnection.machines()
        demo.requestMorningBriefs()
        let brief = demo.morningBriefs.first?.brief
        #expect(brief?.headline == "3 sessions worked, 2 waiting for you, 1 broke")
        // Every session row opens a session the demo has.
        for id in (brief?.worked.map(\.session) ?? []) + (brief?.waiting.compactMap(\.session) ?? []) {
            #expect(demo.current.session(id) != nil, "\(id)")
        }
    }
}
