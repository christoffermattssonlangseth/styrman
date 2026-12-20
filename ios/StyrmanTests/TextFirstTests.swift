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

    func testDetectsLeadPlaybookByRoleAndPrefix() {
        let prompt = "# Styrman Lead playbook\n\nInstructions"
        XCTAssertTrue(LeadPlaybookPresentation.isPlaybook(prompt, role: "lead"))
        XCTAssertFalse(LeadPlaybookPresentation.isPlaybook(prompt, role: "helper"))
        XCTAssertFalse(LeadPlaybookPresentation.isPlaybook(prompt, role: nil))
        XCTAssertFalse(LeadPlaybookPresentation.isPlaybook("Read this: " + prompt, role: "lead"))
        XCTAssertNil(LeadPlaybookPresentation(item: assistant("a", prompt), role: "lead"))
        XCTAssertNil(LeadPlaybookPresentation(item: user("u", "Follow up"), role: "lead"))
    }

    func testTextFirstProducesFoldedPresentationForLeadOpening() throws {
        let prompt = "# Styrman Lead playbook\n\nInstructions\nYour name is Morgan."
        let opening = user("opening", prompt)
        let rows = TextRow.rows([opening], working: false)
        XCTAssertEqual(rows.map(\.id), ["opening"])
        guard case .item(let item)? = rows.first else { return XCTFail("Expected the opening row") }
        let presentation = try XCTUnwrap(LeadPlaybookPresentation(item: item, role: "lead"))
        XCTAssertEqual(presentation.playbook, opening)
        XCTAssertNil(presentation.continuation)
    }

    func testLeadContinuationStaysOutsidePlaybook() throws {
        let context = "# Styrman Lead playbook\n\nInstructions"
        let continuation = "Pick up the handoff.\nStart with the tests."
        let wrapped = "[Styrman background — not a user message]\n" + context + "\n[End Styrman background]"
        let raw = user("opening", wrapped + "\n\n" + continuation)
        let presentation = try XCTUnwrap(LeadPlaybookPresentation(item: raw, role: "lead"))
        XCTAssertEqual(presentation.playbook, user("opening", wrapped))
        XCTAssertEqual(presentation.continuation, user("opening", continuation))

        let notice = TimelineItem.notice(id: "context", text: "Styrman background:\n" + context, warning: false)
        let separated = try XCTUnwrap(LeadPlaybookPresentation(item: notice, role: "lead"))
        XCTAssertEqual(separated.playbook, notice)
        XCTAssertNil(separated.continuation)
        XCTAssertNil(LeadPlaybookPresentation(item: user("task", continuation), role: "lead"))
    }

    func testKeepsRemarksVisibleAndFoldsEachRunOfTools() {
        let items = [
            user("u1"),
            assistant("r1", "Let me look."),
            tool("t1", kind: .read),
            tool("t2", kind: .execute, name: "Bash", title: "Run `cargo test`"),
            assistant("r2", "Almost there."),
            assistant("a1", "All done."),
        ]

        let rows = TextRow.rows(items, working: false)
        XCTAssertEqual(rows.map(\.id), ["u1", "r1", "t1", "r2", "a1"])
        guard case .work(let wid, let folded) = rows[2] else {
            return XCTFail("expected the steps line between the remarks")
        }
        XCTAssertEqual(wid, "t1", "work id is the first tool's id")
        XCTAssertEqual(folded.map(\.id), ["t1", "t2"])
        guard case .item(.assistant(_, let text, _)) = rows[3] else {
            return XCTFail("expected the in-between remark to stay visible")
        }
        XCTAssertEqual(text, "Almost there.")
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
        XCTAssertEqual(rows.map(\.id), ["u1", "t1", "a1", "u2", "r2", "t2", "a2"])
        if case .work(_, let f2) = rows[5] {
            XCTAssertEqual(f2.map(\.id), ["t2"])
        } else {
            XCTFail("expected second turn work row")
        }
    }

    func testWorkingTurnKeepsItsRemarksVisibleToo() {
        let items = [
            user("u1", "first"),
            tool("t1"),
            assistant("a1", "first answer"),
            user("u2", "second"),
            tool("t2"),
            assistant("r2", "still investigating"),
        ]

        let rows = TextRow.rows(items, working: true)
        XCTAssertEqual(rows.map(\.id), ["u1", "t1", "a1", "u2", "t2", "r2"])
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
        XCTAssertEqual(rows.map(\.id), ["u1", "r1", "t1", "p1", "t2", "a1"])
        guard case .item(.permission(let pid, _)) = rows[3] else {
            return XCTFail("expected permission to stay visible")
        }
        XCTAssertEqual(pid, "p1")
    }

    func testOnlyTheFirstStepsLineOfATurnCarriesItsTimeAndUndo() {
        let rows = TextRow.rows([
            user("e7", offset: 0),
            assistant("r1", "Looking.", offset: 5),
            tool("t1"),
            assistant("r2", "Now the fix.", offset: 60),
            tool("t2", kind: .edit),
            assistant("a1", "Fixed.", offset: 120),
        ], working: false)
        XCTAssertEqual(rows.map(\.id), ["e7", "r1", "t1", "r2", "t2", "a1"])
        XCTAssertEqual(TextRow.turnSeq(at: 2, in: rows), 7)
        XCTAssertEqual(TextRow.turnDuration(at: 2, in: rows), 120)
        XCTAssertNil(TextRow.turnSeq(at: 4, in: rows))
        XCTAssertNil(TextRow.turnDuration(at: 4, in: rows))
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
        XCTAssertEqual(label, "Read 2 files · edited a file · ran a command · 3m")
    }

    @MainActor
    func testFormatDuration() {
        XCTAssertNil(WorkLine.formatDuration(-5))
        XCTAssertNil(WorkLine.formatDuration(0))
        XCTAssertNil(WorkLine.formatDuration(4.9))
        XCTAssertNil(WorkLine.formatDuration(.nan))
        XCTAssertNil(WorkLine.formatDuration(.infinity))

        XCTAssertEqual(WorkLine.formatDuration(5), "5s")
        XCTAssertEqual(WorkLine.formatDuration(45), "45s")
        XCTAssertEqual(WorkLine.formatDuration(59), "59s")
        XCTAssertEqual(WorkLine.formatDuration(60), "1m")
        XCTAssertEqual(WorkLine.formatDuration(130), "2m 10s")
        XCTAssertEqual(WorkLine.formatDuration(180), "3m")
        XCTAssertEqual(WorkLine.formatDuration(3599), "59m 59s")
        XCTAssertEqual(WorkLine.formatDuration(3600), "1h")
        XCTAssertEqual(WorkLine.formatDuration(3900), "1h 5m")
        XCTAssertEqual(WorkLine.formatDuration(3945), "1h 5m")
    }

    @MainActor
    func testTurnDurationFromUserToAnswer() {
        let items = [
            user("u1", "fix it", offset: 0),
            tool("t1", kind: .read),
            tool("t2", kind: .edit),
            assistant("a1", "fixed", offset: 130),
        ]
        let rows = TextRow.rows(items, working: false)
        let dur = TextRow.turnDuration(for: "t1", in: rows)
        XCTAssertEqual(dur, 130)
        if case .work(_, let folded) = rows[1] {
            XCTAssertEqual(
                WorkLine.label(folded, cwd: nil, duration: dur),
                "Read a file · edited a file · 2m 10s"
            )
        } else {
            XCTFail("expected work row")
        }
    }

    func testTurnDurationFallbacksAndTurnBoundary() {
        // Skips permission card in the middle of a turn.
        let withPerm = TextRow.rows([
            user("u1", offset: 0),
            tool("t1"),
            permission("p1"),
            assistant("a1", "done", offset: 45),
        ], working: false)
        XCTAssertEqual(TextRow.turnDuration(for: "t1", in: withPerm), 45)

        // No user message before work group: starts at first timestamped group item.
        let noUser = TextRow.rows([
            assistant("r1", "looking", offset: 10),
            tool("t1"),
            assistant("a1", "done", offset: 3910),
        ], working: false)
        XCTAssertEqual(TextRow.turnDuration(for: "t1", in: noUser), 3900)

        // No final answer: ends at last timestamped item of the group.
        let noAnswer = TextRow.rows([
            user("u1", offset: 0),
            tool("t1"),
            assistant("r1", "still going", offset: 75),
        ], working: true)
        XCTAssertEqual(TextRow.turnDuration(for: "t1", in: noAnswer), 75)

        // Does not cross into the next turn's answer.
        let boundary = TextRow.rows([
            user("u1", offset: 0),
            tool("t1"),
            user("u2", offset: 100),
            assistant("a2", "next turn", offset: 200),
        ], working: false)
        XCTAssertNil(TextRow.turnDuration(for: "t1", in: boundary))
    }

    @MainActor
    func testHasFileEditsRecognisesClaudeCodexAndAgyTools() {
        XCTAssertFalse(WorkLine.hasFileEdits([
            tool("r1", kind: .read, name: "Read"),
            tool("b1", kind: .execute, name: "Bash"),
            tool("todo", kind: .other, name: "TodoWrite"),
        ]))

        XCTAssertTrue(WorkLine.hasFileEdits([tool("e1", kind: .edit, name: "Edit")]))
        XCTAssertTrue(WorkLine.hasFileEdits([tool("e2", kind: .other, name: "MultiEdit")]))
        XCTAssertTrue(WorkLine.hasFileEdits([tool("e3", kind: .other, name: "Write")]))
        XCTAssertTrue(WorkLine.hasFileEdits([tool("c1", kind: .other, name: "apply_patch")]))
        XCTAssertTrue(WorkLine.hasFileEdits([tool("a1", kind: .other, name: "replace_file_content")]))
        XCTAssertTrue(WorkLine.hasFileEdits([tool("a2", kind: .other, name: "write_to_file")]))
        XCTAssertTrue(WorkLine.hasFileEdits([tool("a3", kind: .other, name: "edit_file")]))

        let patchTool = TimelineItem.tool(id: "p1", ToolItem(
            call: "p1",
            tool: ToolInfo(
                name: "custom",
                kind: .other,
                title: "Patch",
                input: .object(["patch": .string("*** Begin Patch\n*** Update File: a.swift\n@@\n-a\n+b\n*** End Patch")]),
                locations: []
            ),
            status: .completed,
            output: nil
        ))
        XCTAssertTrue(WorkLine.hasFileEdits([patchTool]))
    }

    func testLastRemarkIsTheLatestOfThisTurnOnly() {
        XCTAssertEqual(TextRow.lastRemark([user("u1"), assistant("a1", "First"), tool("t1"),
                                          assistant("a2", "Now running tests"), tool("t2")]),
                       "Now running tests")
        XCTAssertNil(TextRow.lastRemark([user("u1"), assistant("a1", "Old answer"), user("u2"), tool("t1")]))
    }
}

final class TerminalConversationTests: XCTestCase {
    private func tool(_ kind: ToolKind, title: String) -> ToolInfo {
        ToolInfo(name: kind.rawValue, kind: kind, title: title, input: .object([:]), locations: nil)
    }

    func testShellStyleToolLines() {
        XCTAssertEqual(TerminalLook.toolLine(tool(.execute, title: "cargo test -p styrd"), title: "cargo test -p styrd"), "$ cargo test -p styrd")
        XCTAssertEqual(TerminalLook.toolLine(tool(.edit, title: "Edit src/x.rs"), title: "Edit src/x.rs", counts: (12, 3)), "✎ edit src/x.rs (+12 −3)")
        XCTAssertEqual(TerminalLook.toolLine(tool(.read, title: "Read src/y.rs"), title: "Read src/y.rs"), "↳ read src/y.rs")
    }

    func testOutputFoldsEdgesAndPreservesBlankLines() {
        let fold = TerminalLook.Fold("one\n\nthree\nfour\nfive\nsix\nseven\neight\n")
        XCTAssertEqual(fold.head, "one\n\nthree")
        XCTAssertEqual(fold.tail, "six\nseven\neight")
        XCTAssertEqual(fold.hidden, 2)
        XCTAssertEqual(TerminalLook.Fold("one\r\ntwo\r\n").head, "one\ntwo")
        XCTAssertEqual(TerminalLook.Fold("one\ntwo").hidden, 0)
        XCTAssertEqual(TerminalLook.Fold("").head, "")
    }
}
