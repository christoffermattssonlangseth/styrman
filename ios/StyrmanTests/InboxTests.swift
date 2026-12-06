import Foundation
import Testing
@testable import Styrman

@Suite struct InboxTests {
    private func session(
        _ id: String,
        status: String = "waiting",
        shared: Bool = true,
        updatedMs: Int64 = 1_000
    ) throws -> SessionSummary {
        let json = #"{"id":"\#(id)","agent":"claude","native_id":"n-\#(id)","cwd":"/tmp/repo","title":"\#(id)","shared":\#(shared),"status":"\#(status)","created_ms":500,"updated_ms":\#(updatedMs),"last_seq":1}"#
        return try JSONDecoder().decode(SessionSummary.self, from: Data(json.utf8))
    }

    private func freshDefaults() -> UserDefaults {
        let suite = "InboxTests.\(UUID().uuidString)"
        let d = UserDefaults(suiteName: suite)!
        d.removePersistentDomain(forName: suite)
        return d
    }

    @Test func filtersToSharedNeedsUserAndOrdersApprovalsFirstThenNewest() throws {
        let sessions = [
            try session("working", status: "working", updatedMs: 9_000),
            try session("done", status: "done", updatedMs: 8_000),
            try session("unshared", status: "waiting", shared: false, updatedMs: 7_000),
            try session("wait-old", status: "waiting", updatedMs: 2_000),
            try session("wait-new", status: "waiting", updatedMs: 5_000),
            try session("approve-old", status: "needs_approval", updatedMs: 1_000),
            try session("approve-new", status: "needs_approval", updatedMs: 4_000),
        ]

        let visible = InboxFilter.visible(sessions, cleared: InboxCleared())
        #expect(visible.map(\.id) == ["approve-new", "approve-old", "wait-new", "wait-old"])
    }

    @Test func openPermissionPromotesWaitingSessionAheadOfPlainWaiting() throws {
        let sessions = [
            try session("wait-newer", status: "waiting", updatedMs: 5_000),
            try session("wait-with-perm", status: "waiting", updatedMs: 2_000),
        ]

        let visible = InboxFilter.visible(sessions, openPermissions: ["wait-with-perm"], cleared: InboxCleared())
        #expect(visible.map(\.id) == ["wait-with-perm", "wait-newer"])
    }

    @Test func markDoneHidesUntilUpdatedMsAdvancesAndPersists() throws {
        let defaults = freshDefaults()
        var cleared = InboxCleared.load(from: defaults)
        let s1 = try session("s1", status: "waiting", updatedMs: 3_000)

        #expect(!cleared.isCleared(sessionId: "s1", updatedMs: 3_000))
        cleared.markDone(sessionId: "s1", updatedMs: 3_000, saveTo: defaults)

        let reloaded = InboxCleared.load(from: defaults)
        #expect(reloaded.isCleared(sessionId: "s1", updatedMs: 3_000))
        #expect(InboxFilter.visible([s1], cleared: reloaded).isEmpty)

        // When the session updates to a newer timestamp, it reappears.
        let s1Updated = try session("s1", status: "waiting", updatedMs: 3_001)
        #expect(!reloaded.isCleared(sessionId: "s1", updatedMs: 3_001))
        #expect(InboxFilter.visible([s1Updated], cleared: reloaded).map(\.id) == ["s1"])
    }

    private func labeledSession(
        agent: String = "claude",
        cwd: String? = "/Users/me/work/HagaViewer",
        name: String? = nil,
        title: String? = "Sorry my computer crashed"
    ) throws -> SessionSummary {
        var fields: [String] = [
            #""id":"s1""#,
            #""agent":"\#(agent)""#,
            #""native_id":"n-1""#,
            #""shared":true"#,
            #""status":"waiting""#,
            #""created_ms":500"#,
            #""updated_ms":1000"#,
            #""last_seq":1"#,
        ]
        if let cwd { fields.append(#""cwd":"\#(cwd)""#) }
        if let name { fields.append(#""name":"\#(name)""#) }
        if let title { fields.append(#""title":"\#(title)""#) }
        let json = "{\(fields.joined(separator: ","))}"
        return try JSONDecoder().decode(SessionSummary.self, from: Data(json.utf8))
    }

    @Test func inboxLabelRepoExtractsLastPathComponent() {
        #expect(InboxLabel.repo(cwd: "/Users/me/work/HagaViewer") == "HagaViewer")
        #expect(InboxLabel.repo(cwd: "/Users/me/work/HagaViewer/") == "HagaViewer")
        #expect(InboxLabel.repo(cwd: nil) == nil)
        #expect(InboxLabel.repo(cwd: "") == nil)
        #expect(InboxLabel.repo(cwd: "   ") == nil)
        #expect(InboxLabel.repo(cwd: "/") == nil)
    }

    @Test func inboxLabelPrimaryPrefersRepoAndFallsBackToNameOrTitle() throws {
        let withCwd = try labeledSession(cwd: "/Users/me/work/HagaViewer", title: "Sorry my computer crashed")
        #expect(InboxLabel.primary(withCwd) == "HagaViewer")

        let noCwdWithName = try labeledSession(cwd: nil, name: "Release prep", title: "Some title")
        #expect(InboxLabel.primary(noCwdWithName) == "Release prep")

        let noCwdTitleOnly = try labeledSession(cwd: nil, name: nil, title: "Sorry my computer crashed")
        #expect(InboxLabel.primary(noCwdTitleOnly) == "Sorry my computer crashed")

        let noCwdNoTitle = try labeledSession(agent: "codex", cwd: nil, name: nil, title: nil)
        #expect(InboxLabel.primary(noCwdNoTitle) == "Codex")
    }

    @Test func inboxLabelSecondaryIncludesAgentDistinctTitleAndOptionalMachine() throws {
        let normal = try labeledSession(cwd: "/Users/me/work/HagaViewer", title: "Sorry my computer crashed")
        #expect(InboxLabel.secondary(normal) == "Claude · Sorry my computer crashed")
        #expect(InboxLabel.secondary(normal, machine: "studio") == "Claude · Sorry my computer crashed · studio")

        // When name/title matches the repo name (case-insensitively), don't repeat it.
        let sameName = try labeledSession(cwd: "/Users/me/work/HagaViewer", name: "hagaviewer", title: "Other")
        #expect(InboxLabel.secondary(sameName) == "Claude")
        #expect(InboxLabel.secondary(sameName, machine: "studio") == "Claude · studio")

        // When there is no cwd, primary already shows the title, so secondary doesn't repeat it.
        let noCwd = try labeledSession(cwd: nil, title: "Sorry my computer crashed")
        #expect(InboxLabel.secondary(noCwd) == "Claude")
        #expect(InboxLabel.secondary(noCwd, machine: "studio") == "Claude · studio")
    }
}

@Suite struct ApprovalDeadlineTests {
    @Test func remainingTextFormatsMinutesSecondsAndExpiry() {
        let now = Date(timeIntervalSince1970: 1_700_000_000)
        #expect(ApprovalDeadline.remainingText(until: now.addingTimeInterval(120), now: now) == "2 min left")
        #expect(ApprovalDeadline.remainingText(until: now.addingTimeInterval(61), now: now) == "2 min left")
        #expect(ApprovalDeadline.remainingText(until: now.addingTimeInterval(60), now: now) == "1 min left")
        #expect(ApprovalDeadline.remainingText(until: now.addingTimeInterval(45), now: now) == "45s left")
        #expect(ApprovalDeadline.remainingText(until: now.addingTimeInterval(0.4), now: now) == "1s left")
        #expect(ApprovalDeadline.remainingText(until: now, now: now) == nil)
        #expect(ApprovalDeadline.remainingText(until: now.addingTimeInterval(-10), now: now) == nil)
    }
}
