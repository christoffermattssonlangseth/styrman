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
