import Foundation
import Testing
@testable import Styrman

@Suite struct InboxTests {
    private func session(
        _ id: String,
        status: String = "waiting",
        shared: Bool = true,
        updatedMs: Int64 = 1_000,
        spokeMs: Int64? = nil,
        failedRun: String? = nil
    ) throws -> SessionSummary {
        var spoke = spokeMs.map { #","spoke_ms":\#($0)"# } ?? ""
        if let failedRun {
            spoke += #","checks":{"run":"\#(failedRun)","state":"failed","summary":"3 failing","started_ms":1}"#
        }
        let json = #"{"id":"\#(id)","agent":"claude","native_id":"n-\#(id)","cwd":"/tmp/repo","title":"\#(id)","shared":\#(shared),"status":"\#(status)","created_ms":500,"updated_ms":\#(updatedMs),"last_seq":1\#(spoke)}"#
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

    @Test func groupsMatchingChecksAndUsesTheEarliestFailure() throws {
        let now = Date(timeIntervalSince1970: 100_000)
        let later = try failed("second", branch: "feature-b", at: 99_002_000)
        let earlier = try failed("first", branch: "feature-a", at: 99_001_000)
        let different = try failed("third", key: "different", branch: "feature-c", at: 99_003_000)
        let sameBranch = try failed("fourth", branch: "feature-b", at: 99_004_000)
        let ended = try failed("ended", branch: "feature-d", at: 99_005_000, status: "done")
        let stale = try failed("stale", branch: "feature-e", at: 13_600_000)
        let retested = try failed("retested", branch: "feature-f", at: 99_006_000, checkState: "passed")
        var legacy = try session("legacy")
        let oldJSON = #"{"run":"legacy","state":"failed","summary":"1 failing","started_ms":99000000,"failure":{"key":"shared","branch":"legacy","diagnostic":"error without a command"}}"#
        legacy.checks = try JSONDecoder().decode(ChecksBrief.self, from: Data(oldJSON.utf8))

        let groups = ChecksFailureGroup.grouped(
            [later, legacy, different, sameBranch, earlier, ended, stale, retested].compactMap {
                ChecksFailureGroup.Member($0, now: now)
            }
        )
        let group = try #require(groups["shared"])
        #expect(groups.count == 1)
        #expect(group.headline == "Same failure on 2 branches")
        #expect(group.hint == "Also failing on 1 other branch")
        #expect(group.diagnostic == "error from first\n> extra output")
        #expect(group.members.map(\.id) == ["first", "second", "fourth"])
        #expect(group.members.map(\.label) == ["feature-a · first", "feature-b · second", "feature-b · fourth"])
        #expect(group.prompt.contains("Check command\n> cargo test"))
        #expect(group.prompt.contains("Check output\n> error from first\n> > extra output"))
        #expect(group.prompt.contains("Do not edit other branches."))
        #expect(group.prompt.contains("> feature-b · second"))
        #expect(!group.prompt.contains("feature-c"))
        #expect(ChecksFailureGroup.Member(legacy, now: now) == nil)
    }

    private func failed(
        _ id: String, key: String = "shared", branch: String, at: Int64,
        status: String = "waiting", checkState: String = "failed"
    ) throws -> SessionSummary {
        var value = try session(id, status: status)
        let json = #"{"run":"\#(id)","state":"\#(checkState)","summary":"1 failing","started_ms":\#(at),"failure":{"key":"\#(key)","branch":"\#(branch)","command":"cargo test","finished_ms":\#(at),"diagnostic":"error from \#(id)\n> extra output"}}"#
        value.checks = try JSONDecoder().decode(ChecksBrief.self, from: Data(json.utf8))
        return value
    }

    @Test func prioritizesUrgentCardsByWaitingCountThenRecency() throws {
        var most = try session("most", status: "needs_approval", updatedMs: 1_000)
        most.waitingOn = ["a", "c"]
        var recent = try session("recent", status: "needs_approval", updatedMs: 5_000)
        recent.waitingOn = ["a"]
        var older = try session("older", updatedMs: 3_000)
        older.waitingOn = ["c"]
        let single = try session("single", status: "needs_approval", updatedMs: 8_000)
        let waitingNew = try session("waiting-new", updatedMs: 9_000)
        var waitingOld = try session("waiting-old", updatedMs: 2_000)
        waitingOld.waitingOn = ["a", "b", "c"]

        let visible = InboxFilter.visible(
            [waitingOld, recent, single, waitingNew, older, most],
            openPermissions: ["older"], cleared: InboxCleared()
        )
        #expect(visible.map(\.id) == ["most", "recent", "older", "single", "waiting-new", "waiting-old"])

        most.waitingOn = ["b", "d"]
        let updated = InboxFilter.visible([most, recent], cleared: InboxCleared())
        #expect(updated.map(\.id) == ["most", "recent"])
    }

    @MainActor @Test func showsUnblocksCaptionOnlyForOtherWaitingAgents() throws {
        let oldDaemon = try session("old-daemon")
        #expect(oldDaemon.waitingOn.isEmpty)
        #expect(InboxUnblocks.caption(waitingOn: oldDaemon.waitingOn) == nil)
        #expect(InboxUnblocks.caption(waitingOn: ["a"]) == "Unblocks 2 agents")
        #expect(InboxUnblocks.caption(waitingOn: ["a", "c"]) == "Unblocks 3 agents")

        let json = #"{"id":"b","agent":"claude","native_id":"n","shared":true,"status":"needs_approval","created_ms":1,"updated_ms":2,"last_seq":3,"waiting_on":["a","c"]}"#
        let current = try JSONDecoder().decode(SessionSummary.self, from: Data(json.utf8))
        #expect(current.waitingOn == ["a", "c"])
    }

    @MainActor private func fixtureConnection() throws -> DaemonConnection {
        DaemonConnection(fixtureCredentials: Credentials(
            wsURL: try #require(URL(string: "ws://localhost/v1/ws")),
            token: "test", deviceId: UUID().uuidString, host: "Test Mac"
        ))
    }

    @MainActor @Test func inboxUsesConversationGroupAndAskingRequiresOwnershipOrClaim() throws {
        let connection = try fixtureConnection()
        let now = Int64(Date.now.timeIntervalSince1970 * 1000)
        var first = try failed("first", branch: "one", at: now - 2_000)
        let second = try failed("second", branch: "two", at: now - 1_000)
        connection.applyFixture(sessions: [first, second])
        let machines = Machines(offline: [connection])
        defer { connection.applyFixture() }
        let brief = try #require(second.checks)
        let group = try #require(connection.checkFailureGroup(session: second.id, brief: brief))

        var cleared = InboxCleared()
        cleared.markDone(sessionId: first.id, updatedMs: first.doneTurnMs, failedRun: DoneRule.failedRun(of: first), saveTo: nil)
        let projection = InboxProjection(
            machines: machines, cleared: cleared, hiddenDeckIds: "", claimFilter: .all
        )
        #expect(projection.checkGroupAnchors == [second.id])
        #expect(projection.checkGroupsBySession[second.id] == group)
        #expect(!connection.canAskAboutCheckFailure(group))

        let device = try #require(connection.credentials?.deviceId)
        let person = TeamPerson(id: "me", name: "Me", role: "member", email: nil,
                                devices: [TeamDevice(id: device, name: "Phone")], workspaces: [])
        let claim = InboxClaim(itemKind: .session, itemId: first.id, claimedBy: person.id,
                               claimedByName: person.name, claimedMs: now,
                               handedBy: nil, handedByName: nil, notes: [])
        connection.applyFixture(sessions: [first, second], teamModeSupported: true,
                                teamPeople: [person], claims: [claim])
        #expect(connection.canAskAboutCheckFailure(group))

        first.viewerOwnsSession = true
        connection.applyFixture(sessions: [first, second], teamModeSupported: true, teamPeople: [person])
        #expect(connection.canAskAboutCheckFailure(group))
        first.checks = nil
        connection.applyFixture(sessions: [first, second], teamModeSupported: true, teamPeople: [person])
        connection.publishSessionChanges()
        #expect(!connection.canAskAboutCheckFailure(group))
        #expect(connection.checkFailureGroup(session: second.id, brief: brief) == nil)
    }

    @MainActor @Test func projectingUncachedSessionsDoesNotCreateTimelines() throws {
        let connection = try fixtureConnection()
        let machines = Machines(offline: [connection])
        let approval = try session("approval", status: "needs_approval", updatedMs: 1)
        let sessions = [approval] + (try (1...200).map { i in
            try session("session-\(i)", status: i.isMultiple(of: 2) ? "done" : "waiting", updatedMs: Int64(i))
        })
        // Project before the machine's independent preload of approvals and recent Done sessions.
        connection.applyFixture(sessions: sessions)
        defer { connection.applyFixture() }
        try #require(sessions.allSatisfy { connection.existingTimeline(for: $0.id) == nil })

        let projection = InboxProjection(
            machines: machines, cleared: InboxCleared(), hiddenDeckIds: "", claimFilter: .all
        )

        #expect(projection.items.count == 101)
        #expect(projection.items.first?.id == approval.id)
        #expect(projection.openPermissions.isEmpty)
        // A cache read is queued only after the new timeline is registered.
        #expect(sessions.allSatisfy { connection.existingTimeline(for: $0.id) == nil })
    }

    @MainActor @Test func projectionPromotesOpenApprovalBeforeSummaryUpdates() throws {
        let connection = try fixtureConnection()
        let newer = try session("newer", status: "waiting", updatedMs: 5_000)
        var asking = try session("asking", status: "waiting", updatedMs: 2_000)
        asking.worker = true
        let json = #"{"session":"asking","seq":1,"at_ms":2000,"source":"hook","kind":{"type":"permission_requested","request":"r1","call":null,"tool":{"name":"Bash","kind":"execute","title":"Run ls","input":{}},"reason":null,"options":[],"expires_at_ms":null}}"#
        let event = try JSONDecoder().decode(Event.self, from: Data(json.utf8))
        connection.applyFixture(sessions: [newer, asking], timelines: [asking.id: [event]])
        let machines = Machines(offline: [connection])

        let projection = InboxProjection(
            machines: machines, cleared: InboxCleared(), hiddenDeckIds: "", claimFilter: .all
        )

        #expect(projection.items.map(\.id) == [asking.id, newer.id])
        #expect(projection.openPermissions[asking.id]?.request == "r1")

        let resolution = #"{"session":"asking","seq":2,"at_ms":2100,"source":"hook","kind":{"type":"permission_resolved","request":"r1","outcome":{"outcome":"cancelled"},"by":{"by":"terminal"}}}"#
        let timeline = try #require(connection.existingTimeline(for: asking.id))
        timeline.apply([try JSONDecoder().decode(Event.self, from: Data(resolution.utf8))])
        let updated = InboxProjection(
            machines: machines, cleared: InboxCleared(), hiddenDeckIds: "", claimFilter: .all
        )
        #expect(updated.items.map(\.id) == [newer.id])
        #expect(updated.openPermissions.isEmpty)
    }

    @MainActor @Test func projectionKeepsHiddenDecksOutOfOpenDecks() throws {
        let connection = try fixtureConnection()
        let decks = ["hidden", "visible"].map { id in
            DeckSummary(id: id, title: id, source: "Test", folder: "/tmp", state: .open,
                        answered: 0, total: 1, createdMs: 1_000,
                        labels: DeckLabels(right: "Keep", left: "Skip", up: nil))
        }
        connection.applyFixture(decks: decks)
        let machines = Machines(offline: [connection])

        let projection = InboxProjection(
            machines: machines, cleared: InboxCleared(), hiddenDeckIds: "unknown\nhidden", claimFilter: .all
        )

        #expect(projection.openDeckEntries.map(\.deck.id) == ["visible"])
        #expect(projection.hiddenDeckEntries.map(\.deck.id) == ["hidden"])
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

    @Test func doneIsAgainstTheTurnNotTheTitleChange() throws {
        var cleared = InboxCleared()
        let answered = try session("s1", updatedMs: 3_000, spokeMs: 2_900)
        cleared.markDone(sessionId: "s1", updatedMs: answered.doneTurnMs, saveTo: nil)
        // A title change moves updatedMs only: still cleared.
        let renamed = try session("s1", updatedMs: 4_000, spokeMs: 2_900)
        #expect(InboxFilter.visible([renamed], cleared: cleared).isEmpty)
        // A new reply moves spokeMs: back at once.
        let replied = try session("s1", updatedMs: 5_000, spokeMs: 5_000)
        #expect(InboxFilter.visible([replied], cleared: cleared).map(\.id) == ["s1"])
    }

    @Test func doneNeverHidesAPendingDecision() throws {
        var cleared = InboxCleared()
        cleared.markDone(sessionId: "s1", updatedMs: 9_000, saveTo: nil)
        let approval = try session("s1", status: "needs_approval", updatedMs: 3_000, spokeMs: 2_000)
        #expect(InboxFilter.visible([approval], cleared: cleared).map(\.id) == ["s1"])
        let waiting = try session("s1", status: "waiting", updatedMs: 3_000, spokeMs: 2_000)
        #expect(InboxFilter.visible([waiting], cleared: cleared) { _ in true }.map(\.id) == ["s1"])
        #expect(InboxFilter.visible([waiting], cleared: cleared).isEmpty)
    }

    @Test func macMarksMergeForShowingAndUndoRestores() throws {
        let s1 = try session("s1", updatedMs: 3_000, spokeMs: 3_000)
        let merged = InboxCleared().merging(["s1": 3_000])
        #expect(InboxFilter.visible([s1], cleared: merged).isEmpty)
        // A mark for an older turn leaves a newer answer showing.
        #expect(InboxFilter.visible([s1], cleared: InboxCleared().merging(["s1": 2_000])).map(\.id) == ["s1"])
        var cleared = InboxCleared()
        cleared.markDone(sessionId: "s1", updatedMs: 3_000, saveTo: nil)
        cleared.undo(sessionId: "s1", previous: nil, saveTo: nil)
        #expect(InboxFilter.visible([s1], cleared: cleared).map(\.id) == ["s1"])
    }

    @Test func aNewFailedCheckShowsAClearedAnswerAgain() throws {
        var cleared = InboxCleared()
        // Cleared while checks were still running: no failed run remembered.
        let running = try session("s1", updatedMs: 3_000, spokeMs: 3_000)
        cleared.markDone(sessionId: "s1", updatedMs: running.doneTurnMs, failedRun: DoneRule.failedRun(of: running), saveTo: nil)
        let failed = try session("s1", updatedMs: 3_500, spokeMs: 3_000, failedRun: "r1")
        #expect(InboxFilter.visible([failed], cleared: cleared).map(\.id) == ["s1"])
        // Cleared while that failure showed: stays cleared, until a different run fails.
        cleared.markDone(sessionId: "s1", updatedMs: failed.doneTurnMs, failedRun: DoneRule.failedRun(of: failed), saveTo: nil)
        #expect(InboxFilter.visible([failed], cleared: cleared).isEmpty)
        let again = try session("s1", updatedMs: 3_900, spokeMs: 3_000, failedRun: "r2")
        #expect(InboxFilter.visible([again], cleared: cleared).map(\.id) == ["s1"])
    }

    @Test func macMarkCarriesItsFailedRun() throws {
        let failed = try session("s1", updatedMs: 3_000, spokeMs: 3_000, failedRun: "r1")
        let seen = InboxCleared().merging([DoneMark(session: "s1", turnMs: 3_000, failedRun: "r1")])
        #expect(InboxFilter.visible([failed], cleared: seen).isEmpty)
        let unseen = InboxCleared().merging([DoneMark(session: "s1", turnMs: 3_000)])
        #expect(InboxFilter.visible([failed], cleared: unseen).map(\.id) == ["s1"])
        #expect(DoneRule.hides(turnMs: 3_000, failedRun: nil, session: try session("s1", spokeMs: 3_000)))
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
