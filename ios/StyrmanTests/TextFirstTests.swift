import XCTest
@testable import Styrman

final class TextFirstTests: XCTestCase {
    private let t0 = Date(timeIntervalSince1970: 1_764_000_000)

    private func user(_ id: String, _ text: String = "do it", offset: TimeInterval = 0) -> TimelineItem {
        .user(id: id, text: text, fromPhone: false, at: t0.addingTimeInterval(offset))
    }

    private func assistant(_ id: String, _ text: String, offset: TimeInterval = 0) -> TimelineItem {
        .assistant(id: id, text: text, at: t0.addingTimeInterval(offset))
    }

    private func tool(_ id: String, kind: ToolKind = .read, name: String = "Read",
                      title: String = "Read file", status: ToolStatus = .completed) -> TimelineItem {
        .tool(id: id, ToolItem(
            call: id,
            tool: ToolInfo(name: name, kind: kind, title: title, input: .object([:]), locations: []),
            status: status,
            output: nil
        ))
    }

    private func permission(_ id: String) -> TimelineItem {
        .permission(id: id, PermissionItem(
            request: id,
            tool: ToolInfo(name: "Bash", kind: .execute, title: "Run `ls`", input: .object([:]), locations: []),
            reason: nil,
            options: [],
            expiresAt: nil,
            resolution: nil
        ))
    }

    func testFoldsRemarksAndToolsBetweenUserAndFinalAnswer() {
        let items = [
            user("u1"),
            assistant("r1", "Let me look."),
            tool("t1", kind: .read),
            tool("t2", kind: .execute, name: "Bash", title: "Run `cargo test`"),
            assistant("r2", "Almost there."),
            assistant("a1", "All done."),
        ]

        let rows = TextRow.rows(items, working: false)
        XCTAssertEqual(rows.count, 3)

        guard case .item(.user(let uid, _, _, _)) = rows[0] else {
            return XCTFail("expected user first")
        }
        XCTAssertEqual(uid, "u1")

        guard case .work(let wid, let folded) = rows[1] else {
            return XCTFail("expected work row second")
        }
        XCTAssertEqual(wid, "r1", "work id is the first folded item's id")
        XCTAssertEqual(folded.map(\.id), ["r1", "t1", "t2", "r2"])

        guard case .item(.assistant(let aid, let text, _)) = rows[2] else {
            return XCTFail("expected final answer last")
        }
        XCTAssertEqual(aid, "a1")
        XCTAssertEqual(text, "All done.")
    }

    func testTwoTurnsFoldIndependently() {
        let items = [
            user("u1", "first"),
            tool("t1"),
            assistant("a1", "first answer"),
            user("u2", "second"),
            assistant("r2", "checking"),
            tool("t2", kind: .edit),
            assistant("a2", "second answer"),
        ]

        let rows = TextRow.rows(items, working: false)
        XCTAssertEqual(rows.map(\.id), ["u1", "t1", "a1", "u2", "r2", "a2"])

        if case .work(let id1, let f1) = rows[1] {
            XCTAssertEqual(id1, "t1")
            XCTAssertEqual(f1.map(\.id), ["t1"])
        } else {
            XCTFail("expected first turn work row")
        }

        if case .work(let id2, let f2) = rows[4] {
            XCTAssertEqual(id2, "r2")
            XCTAssertEqual(f2.map(\.id), ["r2", "t2"])
        } else {
            XCTFail("expected second turn work row")
        }
    }

    func testWorkingTrueFoldsLastTurnAssistantRemark() {
        let items = [
            user("u1", "first"),
            tool("t1"),
            assistant("a1", "first answer"),
            user("u2", "second"),
            tool("t2"),
            assistant("r2", "still investigating"),
        ]

        let rows = TextRow.rows(items, working: true)
        XCTAssertEqual(rows.map(\.id), ["u1", "t1", "a1", "u2", "t2"])

        guard case .work(let wid, let folded) = rows[4] else {
            return XCTFail("expected work row for in-progress last turn")
        }
        XCTAssertEqual(wid, "t2")
        XCTAssertEqual(folded.map(\.id), ["t2", "r2"])
    }

    func testPermissionInsideTurnStaysVisible() {
        let items = [
            user("u1"),
            assistant("r1", "Running command."),
            tool("t1", kind: .read),
            permission("p1"),
            tool("t2", kind: .execute),
            assistant("a1", "Done."),
        ]

        let rows = TextRow.rows(items, working: false)
        XCTAssertEqual(rows.map(\.id), ["u1", "r1", "p1", "a1"])

        guard case .work(_, let folded) = rows[1] else {
            return XCTFail("expected work row after user")
        }
        XCTAssertEqual(folded.map(\.id), ["r1", "t1", "t2"])

        guard case .item(.permission(let pid, _)) = rows[2] else {
            return XCTFail("expected permission to stay visible")
        }
        XCTAssertEqual(pid, "p1")
    }

    func testTurnWithOnlyAnswerHasNoWorkRow() {
        let items = [
            user("u1", "hi"),
            assistant("a1", "hello"),
        ]

        let rows = TextRow.rows(items, working: false)
        XCTAssertEqual(rows.map(\.id), ["u1", "a1"])
        for row in rows {
            if case .work = row { XCTFail("unexpected work row") }
        }
    }

    @MainActor
    func testWorkLineLabelIncludesSummaryAndDuration() {
        let items = [
            assistant("r1", "starting", offset: 0),
            tool("t1", kind: .read),
            tool("t2", kind: .read),
            tool("t3", kind: .edit),
            tool("t4", kind: .execute),
            assistant("r2", "wrapping up", offset: 180),
        ]
        let label = WorkLine.label(items, cwd: nil)
        XCTAssertEqual(label, "Read 2 files · edited a file · ran a command · 3 min")
    }
}
