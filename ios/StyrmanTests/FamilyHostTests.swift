import XCTest
@testable import Styrman

final class FamilyHostTests: XCTestCase {
    func testToTheRightComesInFromTheRight() {
        XCTAssertEqual(FamilyHost.edge(from: 1, to: 2), .trailing)
        XCTAssertEqual(FamilyHost.edge(from: 0, to: 3), .trailing)
    }

    func testBackToTheLeftComesInFromTheLeft() {
        XCTAssertEqual(FamilyHost.edge(from: 2, to: 1), .leading)
        XCTAssertEqual(FamilyHost.edge(from: 3, to: 0), .leading)
    }

    private func session(_ id: String, cwd: String, created: Int64) -> SessionSummary {
        let json = #"{"id":"\#(id)","agent":"claude","native_id":"n-\#(id)","cwd":"\#(cwd)","shared":true,"status":"waiting","created_ms":\#(created),"updated_ms":1,"last_seq":1}"#
        return try! JSONDecoder().decode(SessionSummary.self, from: Data(json.utf8))
    }

    func testAgentsInTheSameFolderAreNeighboursOlderToTheLeft() {
        let s = [session("a", cwd: "/r", created: 1), session("b", cwd: "/r", created: 2), session("c", cwd: "/other", created: 3)]
        let noCrew: (String, String) -> (Int, Int)? = { _, _ in nil }
        XCTAssertEqual(FamilyHost.neighbourEdge(from: "a", to: "b", in: s, crewPosition: noCrew), .trailing)
        XCTAssertEqual(FamilyHost.neighbourEdge(from: "b", to: "a", in: s, crewPosition: noCrew), .leading)
        XCTAssertNil(FamilyHost.neighbourEdge(from: "a", to: "c", in: s, crewPosition: noCrew))
        // The crew strip's order wins over the folder's.
        XCTAssertEqual(FamilyHost.neighbourEdge(from: "b", to: "a", in: s, crewPosition: { _, _ in (0, 1) }), .trailing)
    }
}

extension FamilyHostTests {
    func testKeyboardSwitchOrCaret() {
        XCTAssertTrue(AgentNavigation.shouldSwitch(text: "", forced: false))
        XCTAssertFalse(AgentNavigation.shouldSwitch(text: "draft", forced: false))
        XCTAssertFalse(AgentNavigation.shouldSwitch(text: " ", forced: false))
        XCTAssertTrue(AgentNavigation.shouldSwitch(text: "draft", forced: true))
    }

    func testKeyboardNeighbourTargets() {
        let sessions = [session("new", cwd: "/r", created: 3), session("old", cwd: "/r", created: 1),
                        session("mid", cwd: "/r", created: 2), session("elsewhere", cwd: "/other", created: 2)]
        XCTAssertEqual(AgentNavigation.target(from: "mid", direction: -1, sessions: sessions, position: { _ in nil }), "old")
        XCTAssertEqual(AgentNavigation.target(from: "mid", direction: 1, sessions: sessions, position: { _ in nil }), "new")
        XCTAssertNil(AgentNavigation.target(from: "old", direction: -1, sessions: sessions, position: { _ in nil }))
        let positions = ["new": 0, "mid": 1, "old": 2, "elsewhere": 3]
        XCTAssertEqual(AgentNavigation.target(from: "mid", direction: -1, sessions: sessions, position: { positions[$0] }), "new")
        XCTAssertEqual(AgentNavigation.target(from: "mid", direction: 1, sessions: sessions, position: { positions[$0] }), "old")
        XCTAssertNil(AgentNavigation.target(from: "old", direction: 1, sessions: sessions, position: { positions[$0] }))
    }
}
