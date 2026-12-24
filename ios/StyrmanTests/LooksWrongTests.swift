import UIKit
import XCTest
@testable import Styrman

final class LooksWrongTests: XCTestCase {
    func testReportUsesTheMacsNames() throws {
        var report = LooksWrongReport()
        report.note = "twice"
        report.sessions = [.init(session: "s1", lastSeq: 9, items: [.init(id: "7", kind: "assistant", onScreen: true)])]
        report.events = [.init(atMs: 5, what: "connected")]
        let json = try XCTUnwrap(JSONSerialization.jsonObject(with: JSONEncoder().encode(report)) as? [String: Any])
        let session = try XCTUnwrap((json["sessions"] as? [[String: Any]])?.first)
        XCTAssertEqual(session["last_seq"] as? Int, 9)
        XCTAssertEqual((session["items"] as? [[String: Any]])?.first?["on_screen"] as? Bool, true)
        XCTAssertEqual((json["events"] as? [[String: Any]])?.first?["at_ms"] as? Int, 5)
        XCTAssertNil(json["screenshot"])
    }

    func testRepliesDecodeWithoutOptionalFields() throws {
        func decode<T: Decodable>(_ type: T.Type, _ json: String) throws -> T {
            try JSONDecoder().decode(type, from: Data(json.utf8))
        }
        XCTAssertEqual(try decode(LooksWrongSaved.self, #"{"id":"r1"}"#).id, "r1")
        let list = try decode(LooksWrongList.self,
                              #"{"reports":[{"id":"r1","created_ms":3,"note":"n","fix_session":"s","newer":1}]}"#)
        XCTAssertEqual(list.reports?.first?.fixSession, "s")
        XCTAssertEqual(list.reports?.first?.createdMs, 3)
        XCTAssertNil(try decode(LooksWrongList.self, "{}").reports)
        XCTAssertEqual(try decode(LooksWrongFix.self, #"{"queued":true}"#), LooksWrongFix(session: nil, queued: true))
    }

    @MainActor
    func testRowsAreTheOnesInViewAndTheLatest() {
        let items = (1...50).map { TimelineItem.notice(id: "\($0)", text: "", warning: false) }
        let rows = LooksWrong.rows(items, onScreen: ["2", "50", "live-x"])
        XCTAssertEqual(rows.count, 1 + LooksWrong.recentItems + 1)
        XCTAssertEqual(rows.first, .init(id: "2", kind: "notice", onScreen: true))
        XCTAssertEqual(rows.last, .init(id: "live-x", kind: "", onScreen: true))
        XCTAssertEqual(rows.filter(\.onScreen).map(\.id), ["2", "50", "live-x"])
    }

    func testFixSharesNoScreenshotUnlessSaid() throws {
        func wire(_ request: LooksWrongFixRequest) throws -> Bool? {
            let json = try JSONSerialization.jsonObject(with: JSONEncoder().encode(request)) as? [String: Any]
            return json?["share_screenshot"] as? Bool
        }
        XCTAssertEqual(try wire(LooksWrongFixRequest()), false)
        XCTAssertEqual(try wire(LooksWrongFixRequest(shareScreenshot: true)), true)
    }

    @MainActor
    func testOnlyThePicturedWindowsConversationsAreReported() {
        let items = ScreenItems()
        let work = UIWindow(), personal = UIWindow()
        let a = UUID(), b = UUID(), unplaced = UUID()
        items.place(a, in: work)
        items.place(b, in: personal)
        let shown: [UUID: (session: String, machine: String?)] = [
            a: ("z-work", "work-mac"), b: ("a-personal", "home-mac"), unplaced: ("b", nil),
        ]
        XCTAssertEqual(items.conversations(shown, in: work).map(\.session), ["z-work"])
        XCTAssertEqual(items.conversations(shown, in: work).first?.machine, "work-mac")
        XCTAssertEqual(items.conversations(shown, in: personal).map(\.session), ["a-personal"])
        items.place(a, in: nil)
        XCTAssertTrue(items.conversations(shown, in: work).isEmpty)
    }

    @MainActor
    func testToolCallsInViewMarkTheirEvents() {
        let tool = ToolItem(call: "toolu_1", tool: ToolInfo(name: "Bash", kind: .other, title: "ls", input: .null, locations: nil), status: .completed, output: nil)
        let items = [TimelineItem.tool(id: "3", tool)]
            + (10..<40).map { TimelineItem.notice(id: "\($0)", text: "", warning: false) }
        let rows = LooksWrong.rows(items, onScreen: ["toolu_1"])
        XCTAssertEqual(rows.first, .init(id: "3", kind: "tool", onScreen: true))
        XCTAssertFalse(rows.contains { $0.id == "toolu_1" })
    }

    @MainActor
    func testConnectionLogKeepsTheLatestChanges() {
        let log = ConnectionLog()
        log.add("connected")
        log.add("connected")
        XCTAssertEqual(log.events.count, 1)
        for i in 0..<100 { log.add("e\(i)") }
        XCTAssertEqual(log.events.count, ConnectionLog.limit)
        XCTAssertEqual(log.events.last?.what, "e99")
    }
}
