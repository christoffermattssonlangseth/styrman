import Foundation
import Testing
@testable import Styrman

/// "Show older" on the closed tasks: what counts as new, when the row shows, the query,
/// and `next_closed_before` on the wire.
@Suite("TaskPaging")
struct TaskPagingTests {
    private func task(_ id: String, state: DeckState = .done, created: Int64 = 1000) -> TaskSummary {
        TaskSummary(id: id, title: id, source: "", kind: .pick, createdMs: created, state: state, total: 1)
    }

    @Test func onlyNewClosedTasksCount() {
        let fetched = [task("a"), task("b"), task("b"), task("open", state: .open), task("c")]
        let fresh = TaskPaging.newClosed(fetched, known: ["a"])
        #expect(fresh.map(\.id) == ["b", "c"])
    }

    @Test func aDaemonThatIgnoresTheParametersBringsNothingNew() {
        let page = (0..<20).map { task("t\($0)") }
        #expect(TaskPaging.newClosed(page, known: Set(page.map(\.id))).isEmpty)
    }

    @Test func rowShowsOnAFullPageUntilAFetchComesBackEmpty() {
        #expect(!TaskPaging.canShowOlder(closedShown: 3, exhausted: false))
        #expect(TaskPaging.canShowOlder(closedShown: 20, exhausted: false))
        #expect(TaskPaging.canShowOlder(closedShown: 40, exhausted: false))
        #expect(!TaskPaging.canShowOlder(closedShown: 20, exhausted: true))
    }

    @Test func firstQueryHasNoCursorAndLaterOnesSendItVerbatim() {
        let first = TaskPaging.query(cursor: nil)
        #expect(first.first { $0.name == "closed_limit" }?.value == "20")
        #expect(first.contains { $0.name == "closed_before" } == false)
        let next = TaskPaging.query(cursor: "1234:abc")
        #expect(next.first { $0.name == "closed_before" }?.value == "1234:abc")
    }

    @Test func nextClosedBeforeDecodesWhenSentAndIsNilWhenAbsent() throws {
        let with = #"{"tasks":[],"next_closed_before":"99:t1"}"#
        let without = #"{"tasks":[]}"#
        #expect(try TasksJSON.decoder.decode(TaskList.self, from: Data(with.utf8)).nextClosedBefore == "99:t1")
        #expect(try TasksJSON.decoder.decode(TaskList.self, from: Data(without.utf8)).nextClosedBefore == nil)
    }

    @MainActor
    @Test func connectionListsFetchedOlderTasksAfterThePageWithoutDuplicates() {
        let c = DaemonConnection(local: DemoConnection())
        c.humanTasks = [task("open", state: .open), task("a")]
        c.olderClosedTasks = [task("a"), task("z")]
        #expect(c.closedTasks.map(\.id) == ["a", "z"])
    }
}
