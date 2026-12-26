// The work_items JSON here is the shape pinned by crates/styr-core/tests/wire_shape.rs
// (work_items_wire_shape): if one side changes, both test suites must.

import Foundation
import SwiftUI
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
           "outline":["Design the strip","Show progress"],
           "helpers":["H1","H2"],"commit":"abc1234","updated_ms":1764000000000,"helpers_finished":true},
          {"id":"w2","session":"S","title":"Later","stage":"shipping_soon","updated_ms":5},
          {"id":"broken"}
        ]}
        """#
        guard case .workItems(let session, let items, _) = try JSONDecoder().decode(ServerMsg.self, from: Data(frame.utf8)) else {
            Issue.record("Expected work items")
            return
        }
        #expect(session == "S")
        #expect(items.map(\.id) == ["w1", "w2"], "a row that doesn't decode is skipped, not the message")
        #expect(items[0].stage == .needsYou)
        #expect(items[0].note == "Pick a colour")
        #expect(items[0].helpers == ["H1", "H2"])
        let outline = try #require(WorkOutline(items[0]))
        #expect(outline.bullets == ["Design the strip", "Show progress"])
        #expect(outline.done == "Pick a colour")
        #expect(items[1].outline.isEmpty)
        #expect(WorkOutline(items[1]) == nil)
        #expect(items[0].commit == "abc1234")
        #expect(items[0].helpersFinished)
        #expect(items[1].stage == .unknown)
        #expect(items[1].helpers.isEmpty && items[1].note == nil && !items[1].helpersFinished)

        let empty = #"{"type":"work_items","session":"S","items":[]}"#
        guard case .workItems(_, let none, _) = try JSONDecoder().decode(ServerMsg.self, from: Data(empty.utf8)) else {
            Issue.record("Expected work items")
            return
        }
        #expect(none.isEmpty)
    }

    /// The frame pinned by `lead_wait_wire_shape` in Rust.
    @Test func decodesWhatALeadWaitsFor() throws {
        func wait(_ json: String) throws -> LeadWait? {
            guard case .workItems(_, _, let wait) = try JSONDecoder().decode(ServerMsg.self, from: Data(json.utf8)) else {
                Issue.record("Expected work items")
                return nil
            }
            return wait
        }
        let found = try #require(try wait(#"""
        {"type":"work_items","session":"S","items":[],"wait":{"id":"w","state":"waiting","created_ms":1,
         "deadline_ms":1764000000000,"items":[
          {"kind":"helper","id":"H1","label":"Codex (app)","outcome":"done"},
          {"kind":"check","id":"R","label":"Checks (app)","outcome":"pending"},
          {"kind":"deploy","id":"D","label":"Deploy","outcome":"paused"}]}}
        """#))
        #expect(found.items.map(\.label) == ["Codex (app)", "Checks (app)", "Deploy"])
        #expect(found.items.map(\.outcome) == [.done, .pending, .unknown])
        #expect(found.deadlineMs == 1_764_000_000_000)
        #expect(WorkSummary.header([], wait: found) == "waiting for 1 of 3 results")
        #expect(WorkSummary.header([item("a", .review)], wait: found) == "1 in progress · waiting for 1 of 3 results")
        #expect(WorkSummary.header([item("a", .review)], wait: nil) == "1 in progress", "unchanged without a wait")

        #expect(try wait(#"{"type":"work_items","session":"S","items":[]}"#) == nil, "an older daemon")
        #expect(try wait(#"{"type":"work_items","session":"S","items":[],"wait":{"id":1}}"#) == nil, "unreadable: no wait, not an error")
    }

    @Test func aLeadsWaitFollowsTheDaemonAndClears() {
        let connection = DaemonConnection(local: DemoConnection(replyDelay: .milliseconds(1)))
        let work = connection.work(for: "S")
        let wait = LeadWait(items: [.init(label: "Codex (app)", outcome: .pending)], deadlineMs: 5)
        connection.receiveLocal(.workItems(session: "S", items: [], wait: wait))
        #expect(work.wait == wait)
        connection.receiveLocal(.workItems(session: "S", items: []))
        #expect(work.wait == nil)
        connection.receiveLocal(.workItems(session: "S", items: [], wait: wait))
        work.awaitingSubscription = true
        connection.receiveLocal(.subscribed(session: "S", lastSeq: 0))
        #expect(work.wait == nil, "a subscription without a list clears it")
    }

    @Test func workOutlineShowsOnlyStepsAndTheMostRecentNote() throws {
        let noteOnly = WorkItem(id: "a", session: "S", title: "Test", stage: .review,
                                note: "Checks passed", latest: .init(text: "Helper started", atMs: 42))
        #expect(WorkOutline(noteOnly) == nil, "a standalone note stays on the progress card")
        let withSteps = WorkItem(id: "a", session: "S", title: "Test", stage: .review,
                                 note: "Checks passed", outline: ["Test changes"], latest: noteOnly.latest)
        #expect(WorkOutline(withSteps)?.done == "Checks passed")

        let stepsOnly = WorkItem(id: "b", session: "S", title: "Test", stage: .writing,
                                 note: " ", outline: ["", " First ", "Second"])
        let plan = try #require(WorkOutline(stepsOnly))
        #expect(plan.bullets == ["First", "Second"])
        #expect(plan.done == nil)
        #expect(WorkOutline(WorkItem(id: "c", session: "S", title: "Test", stage: .writing,
                                     note: " ", outline: [" "])) == nil)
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
        guard case .workItems(_, let items, _) = try JSONDecoder().decode(ServerMsg.self, from: Data(frame.utf8)) else {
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

        // The row's line: the note, else what a helper said, else the stage; never a command.
        let command = WorkItem.Latest(text: "Codex: Run `git diff --check`", atMs: t(5))
        let noted = WorkItem(id: "e", session: "S", title: "E", stage: .writing, note: "note",
                             latest: command, status: "Testing the import")
        #expect(WorkProgress.secondLine(noted) == "note")
        let said = WorkItem(id: "f", session: "S", title: "F", stage: .writing, latest: command,
                            status: "Testing the import")
        #expect(WorkProgress.secondLine(said) == "Testing the import")
        let silent = WorkItem(id: "g", session: "S", title: "G", stage: .review, latest: command)
        #expect(WorkProgress.secondLine(silent) == "Review")

        let frame = #"""
        {"type":"work_items","session":"S","items":[{"id":"w","session":"S","title":"T","stage":"review","updated_ms":1,
          "steps":[{"stage":"writing","at_ms":1},{"stage":"review","at_ms":2},{"stage":"later","at_ms":3}],
          "latest":{"text":"Codex: Running tests","at_ms":4},"status":"Running the tests"}]}
        """#
        guard case .workItems(_, let items, _) = try JSONDecoder().decode(ServerMsg.self, from: Data(frame.utf8)) else {
            Issue.record("Expected work items")
            return
        }
        #expect(items[0].steps.map(\.stage) == [.writing, .review, .unknown])
        #expect(items[0].latest == .init(text: "Codex: Running tests", atMs: 4))
        #expect(items[0].status == "Running the tests")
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

    // MARK: Work list (session list Work row), `work_overview_wire_shape` in Rust

    @Test func decodesTheWorkOverviewAndSkipsUnknownRows() throws {
        let frame = #"""
        {"type":"work_overview","counts":{"needs_you":1,"active":1,"ready":0},"more":3,"entries":[
          {"kind":"job","group":"needs_you","run":"R","repo":"/r","repo_name":"r","job":"nightly",
           "outcome":"ready","waiting":"Waiting for your review","at_ms":2},
          {"kind":"night","group":"active","id":"N","title":"Speed","state":"building","folder":"/x/beacon","at_ms":1},
          {"kind":"feature","group":"recent","repo":"harbor","item":
            {"id":"w1","session":"S","title":"Work list","stage":"ready","updated_ms":5}},
          {"kind":"deploy","group":"active","at_ms":9},
          {"kind":"feature","group":"active"}
        ]}
        """#
        guard case .workOverview(let overview) = try JSONDecoder().decode(ServerMsg.self, from: Data(frame.utf8)) else {
            Issue.record("Expected a work overview")
            return
        }
        #expect(overview.counts == .init(needsYou: 1, active: 1, ready: 0))
        #expect(overview.more == 3)
        #expect(overview.entries.map(\.id) == ["job:R", "night:N", "feature:S:w1"], "unknown or broken rows are skipped")
        #expect(overview.entries[1].repo == "beacon")
        guard case .feature(let item) = overview.entries[2].kind else { Issue.record("feature"); return }
        #expect(item.stage == .ready && overview.entries[2].atMs == 5)

        guard case .workOverview(let empty) = try JSONDecoder().decode(ServerMsg.self, from: Data(#"{"type":"work_overview"}"#.utf8)) else {
            Issue.record("Expected a work overview")
            return
        }
        #expect(empty == WorkOverview())
    }

    @Test func theWorkIndexMergesMachinesInOrderAndFoldsToOneLine() {
        func feature(_ id: String, _ group: WorkEntry.Group, at: Int64) -> WorkEntry {
            WorkEntry(group: group, kind: .feature(item(id, .writing)), repo: "harbor", atMs: at)
        }
        let a = WorkOverview(counts: .init(needsYou: 0, active: 2, ready: 1),
                             entries: [feature("a-old", .active, at: 1), feature("a-ready", .recent, at: 9),
                                       feature("a-new", .active, at: 5)])
        let b = WorkOverview(counts: .init(needsYou: 1, active: 0, ready: 0),
                             entries: [WorkEntry(group: .needsYou, kind: .night(.init(
                                 id: "n", title: "Night", state: "failed", folder: "/b")), atMs: 2)], more: 4)
        let index = WorkIndex.build([(machine: "A", host: "studio", overview: a), (machine: "B", host: "laptop", overview: b)])
        #expect(index.rows.map(\.entry.id) == ["night:n", "feature:S:a-new", "feature:S:a-old", "feature:S:a-ready"],
                "needs you, then active, then recent; newest first")
        #expect(index.rows.map(\.machine) == ["B", "A", "A", "A"])
        #expect(index.rows[0].host == "laptop", "machine names only with several")
        #expect(index.line == "1 needs you · 2 active · 1 ready")
        #expect(index.shown && index.more == 4)

        let one = WorkIndex.build([(machine: "A", host: "studio", overview: a)])
        #expect(one.rows.allSatisfy { $0.host == nil })
        let onlyFinished = WorkIndex.build([(machine: "A", host: "studio",
                                             overview: WorkOverview(counts: .init(ready: 1), entries: [feature("x", .recent, at: 1)]))])
        #expect(!onlyFinished.shown, "hidden when nothing needs you or is under way")
        #expect(WorkIndex.none.line.isEmpty && !WorkIndex.none.shown)
        #expect(WorkListText.jobOutcome("no_change") == "No change")
        #expect(WorkListText.nightState("reported") == "Report ready")
    }

    @Test func aNewOverviewReplacesTheOldOneAndReachesTheIndex() {
        let machines = DemoConnection.machines()
        let connection = machines.all[0]
        connection.receiveLocal(.workOverview(WorkOverview(counts: .init(active: 1),
            entries: [WorkEntry(group: .active, kind: .feature(item("old", .writing)), atMs: 1)])))
        #expect(machines.workIndex.rows.map(\.entry.id) == ["feature:S:old"])
        // Reconnected: the daemon's first list replaces the earlier one, empty too.
        connection.receiveLocal(.workOverview(WorkOverview()))
        #expect(machines.workIndex == .none)
        #expect(machines.machine(machines.workIndex.rows.first?.machine ?? "local") === connection)
    }

    // MARK: Review fixes

    private func pairedConnection(_ device: String, host: String) throws -> DaemonConnection {
        DaemonConnection(fixtureCredentials: Credentials(
            wsURL: try #require(URL(string: "ws://localhost/v1/ws")),
            token: "test", deviceId: device, host: host
        ))
    }

    @Test func aHelperTappedInTheWorkListOpensOnTheMacThatSentTheRow() throws {
        let studio = try pairedConnection("studio-id", host: "Studio")
        let laptop = try pairedConnection("laptop-id", host: "Laptop")
        let machines = Machines(offline: [studio, laptop])
        laptop.setWorkOverview(WorkOverview(counts: .init(active: 1),
            entries: [WorkEntry(group: .active, kind: .feature(item("x", .writing)), atMs: 1)]))
        let row = try #require(machines.workIndex.rows.first)
        #expect(row.machine == "laptop-id")
        var fallback: WorkListTarget?
        WorkListTarget.open(.session(machine: row.machine, id: "helper-1"), in: machines) { fallback = $0 }
        #expect(fallback == nil)
        #expect(machines.requestedSession == "helper-1")
        #expect(machines.connection(for: "helper-1") === laptop, "on the Mac the row came from")
        // Jobs and nights, and a Mac that's gone, go to the host.
        WorkListTarget.open(.jobs, in: machines) { fallback = $0 }
        #expect(fallback == .jobs)
        WorkListTarget.open(.session(machine: "gone", id: "h"), in: machines) { fallback = $0 }
        #expect(fallback == .session(machine: "gone", id: "h"))
    }

    @Test func aStripClearsWhenItsSessionGoesAway() {
        let connection = DaemonConnection(local: DemoConnection(replyDelay: .milliseconds(1)))
        let work = connection.work(for: "demo-lead")
        #expect(!work.items.isEmpty)
        connection.receiveLocal(.sessionRemoved(id: "demo-lead"))
        #expect(work.items.isEmpty)
    }

    @Test func theOpenStripShowsAFewRowsNeedingYouFirst() {
        var items = (0..<9).map { n in
            item("i\(n)", .writing, updated: Date(timeIntervalSince1970: TimeInterval(1_000 + n)))
        }
        items[0] = WorkItem(id: "asks", session: "S", title: "asks", stage: .writing, updatedMs: 1, asking: "H")
        let rows = WorkSummary.expandedRows(items)
        #expect(rows.count == WorkSummary.expandedMax)
        #expect(rows.map(\.id) == ["asks", "i8", "i7", "i6", "i5", "i4"])
        #expect(WorkSummary.expandedRows(Array(items.prefix(3))).map(\.id) == ["asks", "i1", "i2"], "few rows: as they are")
    }

    /// A helper row: its name, else its worktree folder, never the prompt (its title).
    @Test func helperRowsNameTheFolderNotThePrompt() {
        func helper(_ extra: String, cwd: String? = "/Users/x/work/rev-autohandoff") -> SessionSummary {
            let c = cwd.map { #""cwd":"\#($0)","# } ?? ""
            let json = #"{"id":"h1","agent":"codex",\#(c)"native_id":"n","title":"GOAL: Read-only review of the change","shared":true,"status":"done","created_ms":1,"updated_ms":1,"last_seq":1\#(extra)}"#
            return try! JSONDecoder().decode(SessionSummary.self, from: Data(json.utf8))
        }
        #expect(WorkSummary.helperTitle(helper(",\"role\":\"review\""), id: "h1") == "rev-autohandoff · review")
        #expect(WorkSummary.helperTitle(helper(",\"name\":\"Auth fix\""), id: "h1") == "Auth fix", "a name wins")
        #expect(WorkSummary.helperTitle(helper("", cwd: nil), id: "h1") == "Codex", "no folder: the agent")
        #expect(WorkSummary.helperTitle(nil, id: "abcdefgh12345678") == "Session 12345678", "not loaded yet")
        #expect(WorkSummary.helperDetail(helper("")) == "Codex · done")
    }

    /// The open strip is as tall as its rows, however much room it is offered.
    @Test func theOpenStripHugsItsRows() {
        func height(rows: CGFloat) -> CGFloat {
            let view = HeightCap(max: WorkSummary.openMaxHeight) {
                ScrollView { Color.clear.frame(height: rows) }
            }
            return UIHostingController(rootView: view).sizeThatFits(in: CGSize(width: 390, height: 800)).height
        }
        #expect(height(rows: 40) == 40)
        #expect(height(rows: 600) == WorkSummary.openMaxHeight)
    }

    /// The header's hint says what the tap does, also while the keyboard folds the strip.
    @Test func headerHintMatchesTheTap() {
        #expect(WorkSummary.headerHint(open: true, keyboardUp: false) == "Hides the work items")
        #expect(WorkSummary.headerHint(open: false, keyboardUp: false) == "Shows the work items")
        #expect(WorkSummary.headerHint(open: false, keyboardUp: true) == "Opens the work items after the keyboard hides")
        #expect(WorkSummary.headerHint(open: true, keyboardUp: true) == "Keeps the work items folded after the keyboard hides")
    }
}

@Suite struct WorkLeftTests {
    @Test func conditionsAndTimeDecodeAndReadAsOneLine() throws {
        let json = #"""
        {"id":"w","session":"S","title":"Menu","stage":"checks","updated_ms":1,
         "conditions":[{"text":"Tests pass","kind":"checks","state":"verified","evidence":"Checks: 3 tests pass"},
                       {"text":"device tap test","kind":"owner","state":"missing"},
                       {"text":"later","kind":"owner","state":"from-the-future"}],
         "time":{"due_ms":1200000,"slow_ms":1800000}}
        """#
        let item = try JSONDecoder().decode(WorkItem.self, from: Data(json.utf8))
        #expect(WorkProgress.verifiedLine(item) == "1 of 3 verified · device tap test missing")
        #expect(item.conditions[2].state == .missing)
        #expect(item.time?.label(now: Date(timeIntervalSince1970: 0)) == "about 20 min left")
        #expect(item.time?.label(now: Date(timeIntervalSince1970: 1801)) == "slower than usual")
        #expect(WorkProgress.rowLine(item, now: Date(timeIntervalSince1970: 0))
                == "about 20 min left · 1 of 3 verified · device tap test missing")
    }

    @Test func anOlderDaemonsItemHasNeither() throws {
        let json = #"{"id":"w","session":"S","title":"Menu","stage":"writing","note":"half done"}"#
        let item = try JSONDecoder().decode(WorkItem.self, from: Data(json.utf8))
        #expect(item.conditions.isEmpty)
        #expect(item.time == nil)
        #expect(WorkProgress.rowLine(item) == "half done")
    }

    @Test func confirmEncodes() throws {
        let data = try JSONEncoder().encode(ClientMsg.workConfirm(session: "S", item: "w", condition: "tap", undo: false))
        let object = try #require(try JSONSerialization.jsonObject(with: data) as? [String: Any])
        #expect(object["type"] as? String == "work_confirm")
        #expect(object["item"] as? String == "w")
        #expect(object["condition"] as? String == "tap")
        #expect(object["commit"] == nil)
    }

    @Test func confirmCarriesTheShownCommit() throws {
        let data = try JSONEncoder().encode(
            ClientMsg.workConfirm(session: "S", item: "w", condition: "tap", undo: false, commit: "abc123"))
        let object = try #require(try JSONSerialization.jsonObject(with: data) as? [String: Any])
        #expect(object["commit"] as? String == "abc123")
    }

    @Test func idleTextDecodesAndIsOptional() throws {
        let frame = #"""
        {"type":"work_items","session":"S","items":[
          {"id":"a","session":"S","title":"A","stage":"writing","updated_ms":1,"idle":"Idle 3 days · helper waiting"},
          {"id":"b","session":"S","title":"B","stage":"writing","updated_ms":1}
        ]}
        """#
        guard case .workItems(_, let items, _) = try JSONDecoder().decode(ServerMsg.self, from: Data(frame.utf8)) else {
            Issue.record("Expected work items")
            return
        }
        #expect(items[0].idle == "Idle 3 days · helper waiting")
        #expect(items[1].idle == nil)
    }
}
