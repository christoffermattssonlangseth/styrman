import Foundation
import Testing
import SwiftUI
@testable import Styrman

private func event(_ seq: UInt64, _ kind: String, source: String = "transcript") throws -> Event {
    let json = #"{"session":"S","seq":\#(seq),"at_ms":1764000000000,"source":"\#(source)","kind":\#(kind)}"#
    return try JSONDecoder().decode(Event.self, from: Data(json.utf8))
}

private func tool(_ call: String, _ name: String, _ kind: String, _ title: String, _ input: String,
                  status: String = "pending") -> String {
    #"{"type":"tool_call","call":"\#(call)","tool":{"name":"\#(name)","kind":"\#(kind)","title":"\#(title)","input":\#(input)},"status":"\#(status)"}"#
}

private func reasoning(_ id: String, _ text: String, mode: String = "final") -> String {
    let json = String(data: try! JSONEncoder().encode(text), encoding: .utf8)!
    return #"{"type":"reasoning","message":"\#(id)","text":\#(json),"mode":"\#(mode)"}"#
}

@Suite @MainActor struct ActivityLineTests {
    private func line(_ a: WorkActivity, cwd: String? = "/w/repo") -> String? {
        ActivityText.line(todos: a.todos, stepTool: a.stepTool, thought: a.thought,
                          thoughtIsLatest: a.thoughtIsLatest, cwd: cwd)
    }

    @Test func longReasoningKeepsTheNewestText() throws {
        let a = WorkActivity()
        let chunk = String(repeating: "a", count: 5000)
        a.note(try event(1, reasoning("t", chunk, mode: "delta")))
        a.note(try event(2, reasoning("t", chunk, mode: "delta")))
        a.note(try event(3, reasoning("t", "THE-END", mode: "delta")))
        let t = try #require(a.thought)
        #expect(t.hasSuffix("THE-END"))
        #expect(t.count <= WorkActivity.thoughtLimit)
    }

    @Test func nothingKnownKeepsTheSailingPhrase() {
        #expect(line(WorkActivity()) == nil)
    }

    @Test func theLatestStepIsTheLine() throws {
        let a = WorkActivity()
        a.note(try event(1, tool("c1", "Bash", "execute", "Run `scripts/check`", #"{"command":"cd /w/repo && scripts/check"}"#)))
        #expect(line(a) == "Running scripts/check")
        a.note(try event(2, tool("c2", "Read", "read", "Read /w/repo/ios/SessionDetailView.swift", #"{"file_path":"/w/repo/ios/SessionDetailView.swift"}"#)))
        #expect(line(a) == "Reading SessionDetailView.swift")
    }

    @Test func whileThinkingTheFirstLineOfTheReasoningShows() throws {
        let a = WorkActivity()
        a.note(try event(1, tool("c1", "Read", "read", "Read /w/repo/a.rs", #"{"file_path":"/w/repo/a.rs"}"#)))
        a.note(try event(2, reasoning("r1", "**Checking the loop bound**\n\nThe last line is dropped.")))
        #expect(line(a) == "Checking the loop bound")
        // A step after it takes the line back.
        a.note(try event(3, tool("c2", "Edit", "edit", "Edit /w/repo/a.rs", #"{"file_path":"/w/repo/a.rs"}"#)))
        #expect(line(a) == "Editing a.rs")
        #expect(a.thought?.contains("The last line is dropped.") == true)
    }

    @Test func emptyReasoningShowsNothing() throws {
        let a = WorkActivity()
        a.note(try event(1, reasoning("r0", "")))
        a.note(try event(2, reasoning("r1", "   \n ")))
        #expect(a.thought == nil && line(a) == nil)
        let none = ActivityPanel<EmptyView>.sections(todos: [], thought: a.thought, stepCount: 0)
        #expect(!none.thought && !none.todos && !none.steps)
        // Redacted after real reasoning: the real one stays.
        a.note(try event(3, reasoning("r2", "Plan the change")))
        a.note(try event(4, reasoning("r3", "")))
        #expect(a.thought == "Plan the change")
    }

    @Test func streamedReasoningAppendsToTheSameMessage() throws {
        let a = WorkActivity()
        a.note(try event(1, reasoning("r1", "Look at ", mode: "delta")))
        a.note(try event(2, reasoning("r1", "the parser", mode: "delta")))
        #expect(a.thought == "Look at the parser")
    }

    @Test func todosShowProgressAndTheActiveEntry() throws {
        let a = WorkActivity()
        a.note(try event(1, #"{"type":"plan","entries":[{"content":"Read notes","status":"completed"},{"content":"Merge notes","status":"completed"},{"content":"Write tests","status":"in_progress"},{"content":"Ship","status":"pending"},{"content":"Tell Anna","status":"pending"}]}"#))
        #expect(line(a) == "2/5 · Write tests")
        a.note(try event(2, tool("c1", "Bash", "execute", "Run", #"{"command":"cargo test"}"#)))
        #expect(line(a) == "2/5 · Running cargo test")
        // Everything done: no progress to show.
        a.note(try event(3, #"{"type":"plan","entries":[{"content":"A","status":"completed"}]}"#))
        #expect(line(a) == "Running cargo test")
    }

    @Test func claudeTaskToolsBuildTheList() throws {
        let a = WorkActivity()
        a.note(try event(1, tool("t1", "TaskCreate", "other", "TaskCreate", #"{"subject":"Merge notes"}"#)))
        a.note(try event(2, tool("t1", "TaskCreate", "other", "TaskCreate", #"{"subject":"Merge notes"}"#, status: "completed")))
        a.note(try event(3, tool("t2", "TaskCreate", "other", "TaskCreate", #"{"subject":"Write tests"}"#)))
        #expect(a.todos.map(\.content) == ["Merge notes", "Write tests"])
        a.note(try event(4, tool("u1", "TaskUpdate", "other", "TaskUpdate", #"{"taskId":"1","status":"completed"}"#)))
        a.note(try event(5, tool("u2", "TaskUpdate", "other", "TaskUpdate", #"{"taskId":"2","status":"in_progress"}"#)))
        #expect(line(a) == "1/2 · Write tests")
    }

    @Test func aNewTurnClearsStepAndReasoningButKeepsTheList() throws {
        let a = WorkActivity()
        a.note(try event(1, #"{"type":"plan","entries":[{"content":"Ship","status":"in_progress"}]}"#))
        a.note(try event(2, reasoning("r1", "Thinking")))
        a.note(try event(3, #"{"type":"turn_started","turn":null}"#))
        #expect(a.thought == nil && a.stepTool == nil && a.todos.count == 1)
    }

    @Test func theTimelineFeedsItsActivityAndTheOpenPanelHasTheTurnsSteps() throws {
        let t = SessionTimeline(sessionId: "S")
        t.apply([
            try event(1, #"{"type":"user_message","text":"go","origin":{"from":"terminal"}}"#),
            try event(2, tool("c1", "Bash", "execute", "Run", #"{"command":"ls"}"#)),
            try event(3, reasoning("r1", "Look at the output")),
            try event(4, #"{"type":"plan","entries":[{"content":"Ship","status":"in_progress"}]}"#),
        ])
        #expect(t.activity.thought == "Look at the output" && t.activity.todos.count == 1)
        #expect(t.turnTools().count == 1)
        let shown = ActivityPanel<EmptyView>.sections(todos: t.activity.todos, thought: t.activity.thought, stepCount: t.turnTools().count)
        #expect(shown.todos && shown.thought && shown.steps)
        #expect(t.items.contains(.reasoning(id: "3", notes: ["Look at the output"])))
    }

    @Test func historyKeepsOneReasoningRowPerTurn() throws {
        let t = SessionTimeline(sessionId: "S")
        let start = #"{"type":"turn_started"}"#
        let end = #"{"type":"turn_ended","reason":"completed"}"#
        t.apply(try [
            event(1, start),
            event(2, tool("first-step", "Read", "read", "Read file", "{}", status: "completed")),
            event(3, reasoning("redacted", "")),
            event(4, reasoning("first", "First note")),
            event(5, reasoning("blank", " \n ")),
        ])
        #expect(t.items.first == .reasoning(id: "4", notes: ["First note"]))

        t.apply(try [
            event(6, tool("second-step", "Read", "read", "Read another file", "{}", status: "completed")),
            event(7, reasoning("second", "Second note")),
            event(8, #"{"type":"assistant_message","message":"reply","text":"Done","mode":"final"}"#, source: "hook"),
            event(9, end),
            event(10, start),
            event(11, reasoning("first", "Next turn")),
            event(12, end),
            event(13, start),
            event(14, reasoning("redacted", "")),
            event(15, end),
        ])
        #expect(t.items.map(\.id) == ["4", "2", "6", "8", "11"])
        #expect(t.items.first == .reasoning(id: "4", notes: ["First note", "Second note"]))
        #expect(t.items.last == .reasoning(id: "11", notes: ["Next turn"]))
        #expect(t.conversationHistory.rows.map(\.id) == ["4", "2", "8", "11"])
        #expect(t.textRows(working: false).map(\.id) == ["4", "2", "8", "11"])
    }

    @Test func reasoningReplayKeepsTheRowAndContinuesStreamedNotes() throws {
        let t = SessionTimeline(sessionId: "S")
        let cached = try [
            event(1, #"{"type":"user_message","text":"go","origin":{"from":"terminal"}}"#),
            event(2, reasoning("first", "Look at ", mode: "delta")),
        ]
        let live = try [
            event(3, reasoning("first", "the parser", mode: "delta")),
            event(4, reasoning("second", "Check the output")),
            event(5, reasoning("first", "Look at the parser.", mode: "final")),
        ]
        t.restoreHistory(cached)
        t.apply(cached + live)
        t.apply(cached + live)
        #expect(t.items.map(\.id) == ["1", "2"])
        #expect(t.items.last == .reasoning(id: "2", notes: ["Look at the parser.", "Check the output"]))

        let expected = t.items
        t.resetHistory()
        t.apply(cached + live)
        #expect(t.items == expected)
    }

    @Test func lateReasoningFillsTheSlotWithoutMovingVisibleStepsOrReplies() throws {
        let t = SessionTimeline(sessionId: "S")
        t.apply(try [
            event(1, #"{"type":"user_message","text":"go","origin":{"from":"terminal"}}"#),
            event(2, tool("first-step", "Read", "read", "Read file", "{}", status: "completed")),
        ])
        t.isLive = true
        _ = t.conversationHistory
        t.apply([try event(3, #"{"type":"assistant_message","message":"reply","text":"Working","mode":"delta"}"#)])
        let before = t.conversationHistory.rows.map(\.id)
        let textBefore = t.textRows(working: true).map(\.id)
        #expect(before.count == 4)
        #expect(before.first == "1" && before.suffix(2) == ["2", "3"])
        if case .reasoning(_, let notes) = t.conversationHistory.items[1] {
            #expect(notes.isEmpty)
        } else {
            Issue.record("Reasoning slot is missing")
        }

        t.apply(try [
            event(4, #"{"type":"turn_ended","reason":"completed"}"#),
            event(5, reasoning("first", "First note")),
            event(6, #"{"type":"assistant_message","message":"reply","text":"Done","mode":"final"}"#),
            event(7, reasoning("second", "Second note")),
        ])
        #expect(t.conversationHistory.rows.map(\.id) == before)
        #expect(t.textRows(working: false).map(\.id) == textBefore)
        #expect(t.items[1] == .reasoning(id: "5", notes: ["First note", "Second note"]))
        #expect(t.latestReply?.text == "Done")
    }

    @Test func firstLineStripsMarkdownMarks() {
        #expect(ActivityText.firstLine("## **Title**\nbody") == "Title")
        #expect(ActivityText.firstLine("\n\n  hello  ") == "hello")
        #expect(ActivityText.firstLine("***") == nil)
    }
}
