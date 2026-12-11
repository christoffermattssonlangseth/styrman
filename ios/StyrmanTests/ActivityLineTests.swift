import Foundation
import Testing
import SwiftUI
@testable import Styrman

private func event(_ seq: UInt64, _ kind: String) throws -> Event {
    let json = #"{"session":"S","seq":\#(seq),"at_ms":1764000000000,"source":"transcript","kind":\#(kind)}"#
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
        // Reasoning adds no row to the conversation (the plan row was there before).
        #expect(t.items.count == 3)
    }

    @Test func firstLineStripsMarkdownMarks() {
        #expect(ActivityText.firstLine("## **Title**\nbody") == "Title")
        #expect(ActivityText.firstLine("\n\n  hello  ") == "hello")
        #expect(ActivityText.firstLine("***") == nil)
    }
}
