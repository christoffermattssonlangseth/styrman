import Foundation
import Testing
@testable import Styrman

@Suite struct InboxSavedViewsTests {
    private func session(
        _ id: String,
        cwd: String = "/work/styrman",
        status: String = "waiting",
        checksState: String? = nil,
        extra: String = ""
    ) throws -> SessionSummary {
        let checks = checksState.map {
            #","checks":{"run":"r","state":"\#($0)","summary":"x","started_ms":1}"#
        } ?? ""
        let json = #"{"id":"\#(id)","agent":"claude","native_id":"n-\#(id)","cwd":"\#(cwd)","title":"\#(id)","shared":true,"status":"\#(status)","created_ms":500,"updated_ms":1000,"last_seq":1\#(checks)\#(extra)}"#
        return try JSONDecoder().decode(SessionSummary.self, from: Data(json.utf8))
    }

    private func approval() -> PermissionItem {
        PermissionItem(
            request: "r1",
            tool: ToolInfo(name: "Bash", kind: .execute, title: "swift test", input: .object(["command": .string("swift test")]), locations: nil),
            reason: nil,
            options: [PermissionOption(id: "allow", kind: .allowOnce, label: "Allow")])
    }

    private func question() -> PermissionItem {
        PermissionItem(
            request: "q1",
            tool: ToolInfo(name: "AskUserQuestion", kind: .other, title: "Ship", input: .object([:]), locations: nil),
            reason: nil,
            options: [PermissionOption(id: "answer", kind: .other, label: "Answer")])
    }

    private func freshDefaults() -> UserDefaults {
        let suite = "InboxSavedViewsTests.\(UUID().uuidString)"
        let d = UserDefaults(suiteName: suite)!
        d.removePersistentDomain(forName: suite)
        return d
    }

    // MARK: Filter

    @Test func cardKindsFollowThePermissionThenStatusThenChecks() throws {
        #expect(InboxCardKind.classify(try session("a"), permission: question()) == .question)
        #expect(InboxCardKind.classify(try session("a"), permission: approval()) == .approval)
        #expect(InboxCardKind.classify(try session("a", status: "needs_approval"), permission: nil) == .approval)
        #expect(InboxCardKind.classify(try session("a", checksState: "failed"), permission: nil) == .failedChecks)
        #expect(InboxCardKind.classify(try session("a", checksState: "passed"), permission: nil) == .finished)
        #expect(InboxCardKind.classify(try session("a"), permission: nil) == .finished)
    }

    @Test func aViewWithNothingChosenShowsEverything() throws {
        let all = [try session("a"), try session("b", cwd: "/work/other", status: "needs_approval")]
        let shown = SavedInboxView(name: "Everything").apply(all, permissions: [:]) { _ in "Mac" }
        #expect(shown.map(\.id) == ["a", "b"])
        #expect(SavedInboxView(name: "x").isEmptyFilter)
    }

    @Test func filtersByRepoKindAndMachineTogetherAndKeepsOrder() throws {
        let sessions = [
            try session("styrman-approve", cwd: "/work/styrman", status: "needs_approval"),
            try session("styrman-failed", cwd: "/work/styrman", checksState: "failed"),
            try session("styrman-done", cwd: "/work/styrman"),
            try session("other-approve", cwd: "/work/other", status: "needs_approval"),
            try session("laptop-approve", cwd: "/work/styrman", status: "needs_approval"),
        ]
        let machineOf: (SessionSummary) -> String = { $0.id.hasPrefix("laptop") ? "Laptop" : "Studio" }

        let view = SavedInboxView(name: "Styrman: approvals + failed checks",
                                  repos: ["styrman"], kinds: [.approval, .failedChecks])
        #expect(view.apply(sessions, permissions: [:], machine: machineOf).map(\.id)
                == ["styrman-approve", "styrman-failed", "laptop-approve"])

        let onLaptop = SavedInboxView(name: "Laptop", repos: ["styrman"], kinds: [.approval], machines: ["Laptop"])
        #expect(onLaptop.apply(sessions, permissions: [:], machine: machineOf).map(\.id) == ["laptop-approve"])

        // An open question is a question even when the summary says it is only waiting.
        let questions = SavedInboxView(name: "Questions", kinds: [.question])
        #expect(questions.apply(sessions, permissions: ["styrman-done": question()], machine: machineOf).map(\.id)
                == ["styrman-done"])
    }

    @Test func reposAreMatchedByTheSessionsRepoOrPinnedProjectNotByDisplayLabel() throws {
        // An own-branch worktree counts for its repo, not its checkout folder.
        let worktree = try session("w", cwd: "/tmp/checkouts/abc123", extra: #","own_branch_repo":"/work/styrman""#)
        #expect(InboxViewKeys.repo(worktree) == "styrman")
        #expect(SavedInboxView(name: "x", repos: ["styrman"]).matches(worktree, kind: .finished, machine: "m"))
        #expect(!SavedInboxView(name: "x", repos: ["abc123"]).matches(worktree, kind: .finished, machine: "m"))

        let pinned = try session("p", cwd: "/work/other", extra: #","project":"Atlas""#)
        #expect(SavedInboxView(name: "x", repos: ["Atlas"]).matches(pinned, kind: .finished, machine: "m"))
        #expect(SavedInboxView(name: "x", repos: ["other"]).matches(pinned, kind: .finished, machine: "m"))
    }

    @Test func twoMacsWithTheSameNameStayApartByDeviceId() throws {
        let s = try session("a")
        let first = SavedInboxView(name: "x", machines: ["device-1"])
        #expect(first.matches(s, kind: .finished, machine: "device-1"))
        #expect(!first.matches(s, kind: .finished, machine: "device-2"))
    }

    @Test func editingAViewChangesItsFingerprintAndKeepsItsId() {
        let a = SavedInboxView(id: "a", name: "A", kinds: [.approval])
        var b = a
        b.kinds.insert(.question)
        #expect(a.fingerprint != b.fingerprint)
        var renamed = a
        renamed.name = "Other"
        #expect(a.fingerprint == renamed.fingerprint)
    }

    // MARK: Save and load

    @Test func nothingIsSavedByDefault() {
        let defaults = freshDefaults()
        #expect(SavedInboxViews.load(from: defaults).isEmpty)
        #expect(defaults.object(forKey: SavedInboxViews.defaultsKey) == nil)
    }

    @Test func savedViewsRoundTripAndCanBeEditedAndRemoved() {
        let defaults = freshDefaults()
        let a = SavedInboxView(id: "a", name: "Styrman: approvals + failed checks",
                               repos: ["styrman"], kinds: [.approval, .failedChecks], machines: ["Studio"])
        let b = SavedInboxView(id: "b", name: "Questions", kinds: [.question])
        var views = SavedInboxViews.upserting(a, in: [])
        views = SavedInboxViews.upserting(b, in: views)
        SavedInboxViews.save(views, to: defaults)
        #expect(SavedInboxViews.load(from: defaults) == [a, b])

        var renamed = a
        renamed.name = "Approvals"
        views = SavedInboxViews.upserting(renamed, in: views)
        #expect(views.map(\.name) == ["Approvals", "Questions"])

        views = SavedInboxViews.removing(id: "a", from: views)
        SavedInboxViews.save(views, to: defaults)
        #expect(SavedInboxViews.load(from: defaults) == [b])

        SavedInboxViews.save([], to: defaults)
        #expect(defaults.object(forKey: SavedInboxViews.defaultsKey) == nil)
    }

    @Test func unreadableStoredDataLoadsAsNoViews() {
        let defaults = freshDefaults()
        defaults.set(Data("not json".utf8), forKey: SavedInboxViews.defaultsKey)
        #expect(SavedInboxViews.load(from: defaults).isEmpty)
    }

    @Test func aBlankNameGetsASuggestedOne() {
        #expect(SavedInboxViews.suggestedName(repos: ["styrman"], kinds: [.approval, .failedChecks], machines: [])
                == "styrman: Approvals + Failed checks")
        #expect(SavedInboxViews.suggestedName(repos: [], kinds: [], machines: []) == "New view")
        #expect(SavedInboxViews.suggestedName(repos: [], kinds: [.question], machines: []) == "Questions")
    }

    // MARK: Next

    @Test func nextIsTheCardAfterTheAnsweredOneInShownOrder() {
        let shown = ["a", "b", "c"]
        #expect(InboxNext.after("a", in: shown) == "b")
        #expect(InboxNext.after("b", in: shown) == "c")
        #expect(InboxNext.after("c", in: shown) == nil)
        #expect(InboxNext.after("gone", in: shown) == nil)
    }

    @Test func nextSkipsCardsThatHaveLeftTheLiveList() {
        let shown = ["a", "b", "c", "d"]
        // "b" was resolved in the terminal while "a" was being answered.
        #expect(InboxNext.after("a", in: shown, live: ["c", "d"]) == "c")
        #expect(InboxNext.after("a", in: shown, live: ["d"]) == "d")
        #expect(InboxNext.after("a", in: shown, live: []) == nil)
        #expect(InboxNext.after("d", in: shown, live: ["a"]) == nil)
    }

    // MARK: Stable order

    @Test func beforeTheFirstMergeEverythingShows() {
        let order = InboxStableOrder()
        let layout = order.layout(current: ["a", "b"], scope: "all")
        #expect(layout.ids == ["a", "b"])
        #expect(layout.newCount == 0)
    }

    @Test func aCardThatArrivesWaitsBehindTheChipAndOneThatChangesKeepsItsPlace() {
        var order = InboxStableOrder()
        order.merge(current: ["a", "b", "c"], scope: "all")

        // "c" became urgent and moved first, and "n" arrived: the shown order doesn't move.
        let layout = order.layout(current: ["c", "n", "a", "b"], scope: "all")
        #expect(layout.ids == ["a", "b", "c"])
        #expect(layout.newCount == 1)

        // Tapping the chip (or leaving and returning, or pulling to refresh) merges.
        order.merge(current: ["c", "n", "a", "b"], scope: "all")
        let merged = order.layout(current: ["c", "n", "a", "b"], scope: "all")
        #expect(merged.ids == ["c", "n", "a", "b"])
        #expect(merged.newCount == 0)
    }

    @Test func aCardThatLeavesDropsOutWithoutMovingTheOthers() {
        var order = InboxStableOrder()
        order.merge(current: ["a", "b", "c"], scope: "all")
        let layout = order.layout(current: ["c", "a"], scope: "all")
        #expect(layout.ids == ["a", "c"])
        #expect(layout.newCount == 0)
    }

    @Test func aCardThatLeftAndComesBackCountsAsNew() {
        var order = InboxStableOrder()
        order.merge(current: ["a", "b", "c"], scope: "all")
        order.reconcile(current: ["a", "c"], scope: "all")
        #expect(order.shown == ["a", "c"])
        let layout = order.layout(current: ["b", "a", "c"], scope: "all")
        #expect(layout.ids == ["a", "c"])
        #expect(layout.newCount == 1)
    }

    @Test func anotherViewOrFilterStartsFromWhatItComputes() {
        var order = InboxStableOrder()
        order.merge(current: ["a", "b"], scope: "all")
        let layout = order.layout(current: ["z", "b"], scope: "view-1")
        #expect(layout.ids == ["z", "b"])
        #expect(layout.newCount == 0)
        order.reconcile(current: ["z", "b"], scope: "view-1")
        #expect(order.shown == ["z", "b"])
    }

    @Test func editingAViewShowsWhatItNowMatchesAtOnce() {
        var order = InboxStableOrder()
        order.merge(current: ["a"], scope: "v|approval|Mine")
        // The view now includes questions: its scope changed, so "q" is not held back.
        let layout = order.layout(current: ["q", "a"], scope: "v|approval,question|Mine")
        #expect(layout.ids == ["q", "a"])
        #expect(layout.newCount == 0)
    }

    @Test func anEmptyScreenShowsNewCardsAtOnce() {
        var order = InboxStableOrder()
        order.merge(current: ["a"], scope: "all")
        let layout = order.layout(current: ["n"], scope: "all")
        #expect(layout.ids == ["n"])
        #expect(layout.newCount == 0)
        order.reconcile(current: ["n"], scope: "all")
        #expect(order.shown == ["n"])
    }
}
