// The work_items JSON here is the shape pinned by crates/styr-core/tests/wire_shape.rs
// (work_items_wire_shape): if one side changes, both test suites must.

import Foundation
import Testing
@testable import Styrman

@MainActor
@Suite struct WorkStripTests {
    private func item(_ id: String, _ stage: WorkItem.Stage, updated: Date = .now, finished: Bool = false) -> WorkItem {
        WorkItem(id: id, session: "S", title: id, stage: stage,
                 updatedMs: Int64(updated.timeIntervalSince1970 * 1000), helpersFinished: finished)
    }

    @Test func decodesWorkItemsAndToleratesNewStagesAndBadRows() throws {
        let frame = #"""
        {"type":"work_items","session":"S","items":[
          {"id":"w1","session":"S","title":"Work strip","stage":"needs_you","note":"Pick a colour",
           "helpers":["H1","H2"],"commit":"abc1234","updated_ms":1764000000000,"helpers_finished":true},
          {"id":"w2","session":"S","title":"Later","stage":"shipping_soon","updated_ms":5},
          {"id":"broken"}
        ]}
        """#
        guard case .workItems(let session, let items) = try JSONDecoder().decode(ServerMsg.self, from: Data(frame.utf8)) else {
            Issue.record("Expected work items")
            return
        }
        #expect(session == "S")
        #expect(items.map(\.id) == ["w1", "w2"], "a row that doesn't decode is skipped, not the message")
        #expect(items[0].stage == .needsYou)
        #expect(items[0].note == "Pick a colour")
        #expect(items[0].helpers == ["H1", "H2"])
        #expect(items[0].commit == "abc1234")
        #expect(items[0].helpersFinished)
        #expect(items[1].stage == .unknown)
        #expect(items[1].helpers.isEmpty && items[1].note == nil && !items[1].helpersFinished)

        let empty = #"{"type":"work_items","session":"S","items":[]}"#
        guard case .workItems(_, let none) = try JSONDecoder().decode(ServerMsg.self, from: Data(empty.utf8)) else {
            Issue.record("Expected work items")
            return
        }
        #expect(none.isEmpty)
    }

    @Test func summaryLineCountsByStage() {
        let items = [
            item("a", .writing), item("b", .review), item("c", .fixing),
            item("d", .ready), item("e", .needsYou), item("f", .installed),
        ]
        #expect(WorkSummary.line(items) == "1 needs you · 3 in progress · 1 ready to install · 1 installed")
        #expect(WorkSummary.line([item("a", .writing), item("b", .checks), item("c", .writing), item("d", .ready)])
                == "3 in progress · 1 ready to install")
        #expect(WorkSummary.line([item("a", .ready)]) == "1 ready to install")
    }

    @Test func droppedHideAtOnceAndInstalledAfterMidnight() throws {
        var calendar = Calendar(identifier: .gregorian)
        calendar.timeZone = try #require(TimeZone(identifier: "Europe/Stockholm"))
        let now = try #require(calendar.date(from: DateComponents(year: 2026, month: 12, day: 21, hour: 9)))
        let lastNight = now.addingTimeInterval(-10 * 3600)  // 23:00 yesterday
        let thisMorning = now.addingTimeInterval(-3600)
        let items = [
            item("open", .writing, updated: lastNight),
            item("dropped", .dropped, updated: now),
            item("installed-yesterday", .installed, updated: lastNight),
            item("installed-today", .installed, updated: thisMorning),
        ]
        #expect(WorkSummary.visible(items, now: now, calendar: calendar).map(\.id) == ["open", "installed-today"])
        #expect(WorkSummary.visible([item("x", .dropped)]).isEmpty, "only dropped: the strip is hidden")
    }

    @Test func anAskingHelperMeansNeedsYouAndChecksDecode() throws {
        let frame = #"""
        {"type":"work_items","session":"S","items":[
          {"id":"w1","session":"S","title":"T","stage":"review","asking":"H1","updated_ms":1,
           "checks":{"run":"R","state":"failed","summary":"3 failing","started_ms":2}},
          {"id":"w2","session":"S","title":"U","stage":"installed","asking":"H2","updated_ms":1}
        ]}
        """#
        guard case .workItems(_, let items) = try JSONDecoder().decode(ServerMsg.self, from: Data(frame.utf8)) else {
            Issue.record("Expected work items")
            return
        }
        #expect(items[0].stage == .review)
        #expect(items[0].shownStage == .needsYou)
        #expect(WorkSummary.stageText(items[0]) == "Needs you")
        #expect(items[0].checks?.isBad == true)
        #expect(items[0].checks?.summary == "3 failing")
        #expect(items[1].shownStage == .installed, "closed stays closed")
        #expect(WorkSummary.line([items[0]]) == "1 needs you")
    }

    @Test func progressFollowsTheStepsWithTheirTimes() throws {
        let t = { (s: Int64) in Int64(1_766_300_000_000) + s * 1000 }
        let review = WorkItem(id: "a", session: "S", title: "A", stage: .fixing,
                              steps: [.init(stage: .writing, atMs: t(0)), .init(stage: .review, atMs: t(60)),
                                      .init(stage: .fixing, atMs: t(120))])
        #expect(WorkProgress.current(review) == .fixing)
        #expect(WorkProgress.hint(review) == "Fixing · step 3 of 6")
        #expect(WorkProgress.reached(.review, in: review)?.timeIntervalSince1970 == Double(t(60)) / 1000)
        #expect(WorkProgress.reached(.checks, in: review) == nil)

        // Needs you and dropped aren't steps: the last step it was on stays current.
        let asked = WorkItem(id: "b", session: "S", title: "B", stage: .needsYou,
                             steps: [.init(stage: .writing, atMs: t(0)), .init(stage: .checks, atMs: t(30)),
                                     .init(stage: .needsYou, atMs: t(40))])
        #expect(WorkProgress.current(asked) == .checks)
        #expect(WorkProgress.index(asked) == 3)
        #expect(WorkProgress.current(WorkItem(id: "c", session: "S", title: "C", stage: .dropped)) == .writing)
        #expect(WorkProgress.hint(WorkItem(id: "d", session: "S", title: "D", stage: .installed)) == "Installed · step 6 of 6")

        // The row's line: the newest status first, else the note.
        let latest = WorkItem(id: "e", session: "S", title: "E", stage: .writing, note: "note",
                              latest: .init(text: "Codex: Running tests", atMs: t(5)))
        #expect(WorkProgress.latestText(latest) == "Codex: Running tests")
        #expect(WorkProgress.latestText(WorkItem(id: "f", session: "S", title: "F", stage: .writing, note: "note")) == "note")

        let frame = #"""
        {"type":"work_items","session":"S","items":[{"id":"w","session":"S","title":"T","stage":"review","updated_ms":1,
          "steps":[{"stage":"writing","at_ms":1},{"stage":"review","at_ms":2},{"stage":"later","at_ms":3}],
          "latest":{"text":"Codex: Running tests","at_ms":4}}]}
        """#
        guard case .workItems(_, let items) = try JSONDecoder().decode(ServerMsg.self, from: Data(frame.utf8)) else {
            Issue.record("Expected work items")
            return
        }
        #expect(items[0].steps.map(\.stage) == [.writing, .review, .unknown])
        #expect(items[0].latest == .init(text: "Codex: Running tests", atMs: 4))
    }

    @Test func finishedHelperShowsUntilTheAgentMarksIt() {
        #expect(WorkSummary.stageText(item("a", .writing, finished: true)) == "Helper finished")
        #expect(WorkSummary.stageText(item("a", .writing)) == "Writing")
        #expect(WorkSummary.stageText(item("a", .ready, finished: true)) == "Ready")
        #expect(WorkSummary.stageText(item("a", .needsYou)) == "Needs you")
    }

    @Test func openStateIsPerSession() {
        var list = ""
        list = WorkSummary.toggle("A", in: list)
        list = WorkSummary.toggle("B", in: list)
        #expect(WorkSummary.isOpen("A", in: list) && WorkSummary.isOpen("B", in: list))
        list = WorkSummary.toggle("A", in: list)
        #expect(!WorkSummary.isOpen("A", in: list) && WorkSummary.isOpen("B", in: list))
        #expect(!WorkSummary.isOpen("AB", in: "A B"), "ids, not substrings")
        for n in 0..<40 { list = WorkSummary.toggle("S\(n)", in: list) }
        #expect(list.split(separator: " ").count == 30)
    }

    @Test func connectionKeepsEachSessionsItemsApart() {
        let connection = DaemonConnection(local: DemoConnection(replyDelay: .milliseconds(1)))
        let lead = connection.work(for: "demo-lead")
        #expect(lead.items.map(\.id) == ["demo-work-cap", "demo-work-counter"], "the demo lead has work")
        #expect(connection.work(for: "demo-lead") === lead, "one holder per session")
        connection.receiveLocal(.workItems(session: "other", items: [item("x", .review)]))
        #expect(lead.items.count == 2)
        #expect(connection.work(for: "other").items.map(\.id) == ["x"])
        connection.receiveLocal(.workItems(session: "demo-lead", items: []))
        #expect(lead.items.isEmpty, "an empty list clears the strip")
    }

    @Test func aSubscriptionWithoutAListClearsLeftoverRows() {
        let connection = DaemonConnection(local: DemoConnection(replyDelay: .milliseconds(1)))
        let work = connection.work(for: "S")
        connection.receiveLocal(.workItems(session: "S", items: [item("x", .review)]))
        connection.receiveLocal(.subscribed(session: "S", lastSeq: 0))
        #expect(work.items.map(\.id) == ["x"], "items that came with the subscription stay")
        // Resubscribed (a new connection) and the daemon had nothing to send.
        work.awaitingSubscription = true
        connection.receiveLocal(.subscribed(session: "S", lastSeq: 0))
        #expect(work.items.isEmpty)
    }
}
