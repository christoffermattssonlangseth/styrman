import Foundation
import Security
import Testing
@testable import Styrman

@MainActor
struct DemoConnectionTests {
    @Test func startLeadErrorsStaySeparateFromSessionErrors() {
        let connection = DemoConnection.machines().current
        connection.receiveLocal(.error("New Session failed"))
        #expect(connection.startLeadError == nil)

        connection.receiveLocal(.error("Lead launch failed", id: "start-lead"))
        #expect(connection.startLeadError == "Lead launch failed")
        #expect(connection.lastError == "New Session failed")

        connection.receiveLocal(.error("unknown variant `start_lead`"))
        #expect(connection.startLeadError == "Update Styrman on this Mac to start the Lead from the app.")
        #expect(connection.lastError == "New Session failed")
    }

    @Test(arguments: ["allow-once", "deny"])
    func approvalResolves(option: String) throws {
        let demo = DemoConnection.machines()
        let connection = demo.current
        let session = "demo-approval"
        let timeline = connection.timeline(for: session)
        let permission = try #require(timeline.openPermissions.first)

        #expect(connection.resolvePermission(session: session, request: permission.request, option: option))
        #expect(timeline.openPermissions.isEmpty)
        #expect(connection.session(session)?.status == .waiting)
        #expect(connection.credentials == nil)
        #expect(demo.all.count == 1)
    }

    @Test func sendingAddsUserMessageAndReply() async throws {
        let connection = DaemonConnection(local: DemoConnection(replyDelay: .milliseconds(50)))
        let session = "demo-lead"
        let timeline = connection.timeline(for: session)
        let previousSequence = timeline.lastSeq

        #expect(connection.sendPrompt(session: session, text: "Check the delay bounds."))
        #expect(timeline.lastSeq == previousSequence + 1)
        #expect(timeline.items.contains {
            if case .user(_, "Check the delay bounds.", true, _, _) = $0 { return true }
            return false
        })
        try await Task.sleep(for: .milliseconds(50))
        for _ in 0..<20 where timeline.lastSeq == previousSequence + 1 {
            try await Task.sleep(for: .milliseconds(25))
        }
        #expect(timeline.lastSeq == previousSequence + 2)
        #expect(timeline.items.contains {
            if case .assistant(_, let text, _) = $0 { return text.contains("next pass") }
            return false
        })
        #expect(timeline.pending.isEmpty)
    }

    @Test func deckAnswersSurviveReopeningAndResetOnReentry() async throws {
        let connection = DemoConnection.machines().current
        let summary = try #require(connection.openDecks.first)
        let deck = try await connection.fetchDeck(summary.id)
        let first = try #require(deck.items.first)
        #expect(try await !connection.fetchDeckImage(deck.id, item: first.n).isEmpty)

        for item in deck.items {
            _ = try await connection.postDeckAnswer(deck.id, itemId: item.id, label: deck.labels.right)
        }
        let reopened = try await connection.fetchDeck(deck.id)
        #expect(reopened.items.allSatisfy { $0.label == deck.labels.right })
        #expect(reopened.state == .done)
        #expect(connection.openDecks.isEmpty)

        let fresh = try await DemoConnection.machines().current.fetchDeck(deck.id)
        #expect(fresh.answered == 0)
        #expect(fresh.state == .open)
    }
}

@MainActor
struct DaemonReconnectTests {
    @Test func inboxCatchUpReplacesAndDismissesOneMachinesCard() async throws {
        let first = try TestConnection()
        let second = try TestConnection()
        defer {
            first.cleanUp()
            second.cleanUp()
        }
        let session = stopSession("S", status: .needsApproval)
        let firstSocket = try await connectForStopAll(first, sessions: [session])
        let secondSocket = try await connectForStopAll(second, sessions: [session])
        let machines = Machines(offline: [first.connection, second.connection])
        #expect(machines.catchUpInbox.isEmpty)

        firstSocket.push(catchUpFrame(until: 121_000, waiting: 2))
        secondSocket.push(catchUpFrame(until: 122_000, waiting: 1))
        try await wait { machines.catchUpInbox.count == 2 }
        #expect(first.connection.catchUp?.inboxSections.map(\.title) == ["2 agents waiting on you"])

        firstSocket.push(catchUpFrame(until: 123_000, waiting: 1))
        try await wait { machines.catchUpInbox.first?.summary.untilMs == 123_000 }
        #expect(machines.catchUpInbox.count == 2)
        first.connection.clearCatchUp()
        #expect(machines.catchUpInbox.map(\.key) == [ObjectIdentifier(second.connection)])
    }

    @Test func inboxCatchUpClearsWhenASessionIsRemovedOrTheReplacementListShrinks() async throws {
        let test = try TestConnection()
        defer { test.cleanUp() }
        let shown = stopSession("S", status: .needsApproval)
        let unseen = stopSession("other", status: .needsApproval)
        let socket = try await connectForStopAll(test, sessions: [shown, unseen])
        let machines = Machines(offline: [test.connection])

        socket.push(catchUpFrame(until: 121_000, waiting: 1))
        try await wait { machines.catchUpInbox.count == 1 }
        socket.push(#"{"type":"session_removed","id":"S"}"#)
        try await wait { test.connection.session("S") == nil }
        #expect(machines.catchUpInbox.isEmpty)

        socket.sessions([shown, unseen], core: true)
        socket.push(catchUpFrame(until: 122_000, waiting: 22))
        try await wait { machines.catchUpInbox.count == 1 }
        socket.sessions([shown], core: true)
        try await wait { test.connection.session("other") == nil }
        #expect(machines.catchUpInbox.isEmpty)

        socket.sessions([], core: true)
        socket.push(catchUpFrame(until: 123_000, waiting: 1))
        socket.sessions([unseen], core: true)
        try await wait { test.connection.session("other") != nil }
        #expect(machines.catchUpInbox.isEmpty)
    }

    @Test func inboxCatchUpSurvivesBriefReconnectsAndClearsForANewEmptyGap() async throws {
        let test = try TestConnection()
        defer { test.cleanUp() }
        let session = stopSession("S", status: .needsApproval)
        let socket = try await connectForStopAll(test, sessions: [session])
        let machines = Machines(offline: [test.connection])
        socket.push(catchUpFrame(until: 121_000, waiting: 1))
        try await wait { machines.catchUpInbox.count == 1 }

        for since in [nil, 1000, 130_000] as [Int64?] {
            let nextIndex = test.sockets.count
            test.connection.disconnect()
            test.connection.connect()
            try await wait { test.sockets.count == nextIndex + 1 }
            test.sockets[nextIndex].hello(catchUpSinceMs: since)
            test.sockets[nextIndex].sessions([session])
            try await wait { test.connection.sessionsLoaded }
            #expect(machines.catchUpInbox.isEmpty == (since == 130_000))
        }
        #expect(machines.catchUpInbox.isEmpty)
    }

    private func catchUpFrame(until: Int, waiting: Int) -> String {
        """
        {"type":"catch_up","since_ms":1000,"until_ms":\(until),
         "items":{"answered":[],"expired":[],"waiting":[{"session":"S","title":"Run tests","since_ms":1000,"question":false}]},
         "counts":{"answered":0,"expired":0,"waiting":\(waiting)}}
        """
    }

    @Test func stopAllInterruptsOnlyEligibleSessionsOnEachConnectedMachine() async throws {
        let first = try TestConnection()
        let second = try TestConnection()
        let offline = try TestConnection()
        defer {
            first.cleanUp()
            second.cleanUp()
            offline.cleanUp()
        }

        let firstSocket = try await connectForStopAll(first, sessions: [
            stopSession("working", status: .working),
            stopSession("idle", status: .waiting),
            stopSession("done", status: .done),
            stopSession("unshared", status: .working, shared: false),
            stopSession("no-wrapper", status: .working, wrapped: false),
            stopSession("outdated", status: .needsApproval, outdated: true),
        ])
        let secondSocket = try await connectForStopAll(second, sessions: [
            stopSession("approval", status: .needsApproval),
            stopSession("other-working", status: .working),
        ])
        let offlineSocket = try await connectForStopAll(offline, sessions: [stopSession("offline", status: .working)])
        let machines = Machines(offline: [first.connection, second.connection, offline.connection])
        #expect(machines.stoppableCount == 4)
        offline.connection.disconnect()
        #expect(offline.connection.sessions.count == 1)

        #expect(machines.stoppableCount == 3)
        let stopped = machines.stopAll()
        #expect(stopped == 3)
        #expect(firstSocket.interruptedSessions == ["working"])
        #expect(secondSocket.interruptedSessions.sorted() == ["approval", "other-working"])
        #expect(offlineSocket.interruptedSessions.isEmpty)
    }

    @Test func stopAllConfirmationWaitsForConsentAndRechecksItsTargets() async throws {
        let test = try TestConnection()
        defer { test.cleanUp() }
        let stillWorking = stopSession("still-working", status: .working)
        let socket = try await connectForStopAll(test, sessions: [
            stillWorking, stopSession("finished", status: .working),
        ])
        let machines = Machines(offline: [test.connection])

        machines.requestStopAll()
        #expect(machines.stopAllConfirmation?.count == 2)
        #expect(socket.interruptedSessions.isEmpty)
        machines.dismissStopAll()
        #expect(machines.stopAllConfirmation == nil)
        #expect(socket.interruptedSessions.isEmpty)

        machines.requestStopAll()
        let targets = try #require(machines.stopAllConfirmation)
        #expect(targets.map(\.name).sorted() == ["harbor / finished", "harbor / still-working"])
        socket.sessions([
            stillWorking, stopSession("finished", status: .done), stopSession("new", status: .working),
        ])
        try await wait { test.connection.session("new") != nil }
        let stopped = machines.stopAll(confirmed: targets)
        #expect(stopped == 1)
        #expect(socket.interruptedSessions == ["still-working"])

        // Nothing running: the always-present menu item opens an empty confirmation
        // (the dialog says so) and stops nothing.
        machines.dismissStopAll()
        socket.sessions([stopSession("still-working", status: .done)])
        try await wait { test.connection.session("new") == nil }
        machines.requestStopAll()
        #expect(machines.stopAllConfirmation?.isEmpty == true)
        #expect(machines.stopAll(confirmed: machines.stopAllConfirmation) == 0)
    }

    @Test func stopAllIsUnavailableInDemoMode() {
        let demo = DemoConnection.machines()
        demo.current.receiveLocal(.sessions([
            SampleContent.session(id: "demo", agent: "claude", cwd: "/demo/harbor", status: "working",
                                  createdMs: 1, updatedMs: 1, lastSeq: 0, terminal: true),
        ]))
        #expect(demo.stoppableCount == 0)
        demo.requestStopAll()
        #expect(demo.stopAllConfirmation == nil)
        let stopped = demo.stopAll()
        #expect(stopped == 0)
    }

    private func connectForStopAll(_ test: TestConnection, sessions: [String]) async throws -> TestSocket {
        test.connection.connect()
        try await wait { test.sockets.count == 1 }
        let socket = test.sockets[0]
        socket.hello()
        socket.sessions(sessions)
        try await wait { test.connection.state == .connected && test.connection.sessionsLoaded }
        return socket
    }

    private func stopSession(_ id: String, status: SessionStatus, shared: Bool = true, wrapped: Bool = true,
                             outdated: Bool = false) -> String {
        #"""
        {"id":"\#(id)","agent":"claude","native_id":"\#(id)","cwd":"/work/harbor","name":"\#(id)",
         "shared":\#(shared),"status":"\#(status.rawValue)","in_terminal_wrapper":\#(wrapped),"outdated":\#(outdated),
         "created_ms":1,"updated_ms":1,"last_seq":0}
        """#
    }

    @Test func resumeKeepsAHealthySocketButReplacesOneThatStopsPonging() async throws {
        let test = try TestConnection()
        defer { test.cleanUp() }
        let connection = test.connection
        connection.pingTimeout = .milliseconds(50)
        connection.heartbeatInterval = .seconds(60)
        connection.appResumed()
        try await wait { test.sockets.count == 1 }
        let first = test.sockets[0]
        first.hello()
        try await wait { connection.state == .connected }

        connection.appEnteredBackground()
        connection.appResumed()
        #expect(first.pings.count == 1)
        let pong = try #require(first.pings.first)
        pong(true)
        try await Task.sleep(for: .milliseconds(90))
        #expect(!first.closed)
        #expect(connection.state == .connected)

        connection.appEnteredBackground()
        connection.appResumed()
        try #require(first.pings.count == 2)
        try await wait { test.sockets.count == 2 }
        #expect(!first.closed)
        #expect(connection.state == .connected)
        #expect(!connection.troubled)

        test.sockets[1].hello()
        try await wait { first.closed && test.sockets[1].wrote }
        first.pings[1](false) // A callback from the closed socket can arrive late.
        try await Task.sleep(for: .milliseconds(20))
        #expect(test.sockets.count == 2)
        #expect(!connection.troubled)
    }

    @Test func heartbeatPausesInBackgroundAndDetectsSilentDeathInForeground() async throws {
        let test = try TestConnection()
        defer { test.cleanUp() }
        let connection = test.connection
        connection.heartbeatInterval = .milliseconds(50)
        connection.pingTimeout = .milliseconds(80)
        connection.appResumed()
        try await wait { test.sockets.count == 1 }
        let first = test.sockets[0]
        first.hello()
        try await wait { connection.state == .connected }
        connection.appEnteredBackground()
        try await Task.sleep(for: .milliseconds(150))
        #expect(first.pings.isEmpty)
        #expect(connection.state == .connected)

        connection.appResumed()
        let pong = try #require(first.pings.first)
        pong(true)
        try await wait { first.pings.count == 2 }
        // The periodic probe fails without a receive error from the old socket.
        first.pings[1](false)
        try await wait { test.sockets.count == 2 }
        #expect(!first.closed)
        #expect(connection.state == .connected)
        test.sockets[1].hello()
        try await wait { first.closed }
    }

    @Test func theFirstMissStartsAHandoffAndALatePongKeepsTheOldSocket() async throws {
        let test = try TestConnection()
        defer { test.cleanUp() }
        let connection = test.connection
        connection.heartbeatInterval = .milliseconds(30)
        connection.pingTimeout = .milliseconds(60)
        connection.appResumed()
        try await wait { test.sockets.count == 1 }
        let first = test.sockets[0]
        first.hello()
        try await wait { connection.state == .connected }
        try await wait { test.sockets.count == 2 }
        #expect(first.pings.count == 2)
        // A pong arriving after two deadlines still proves the socket is alive.
        try await wait { first.pings.count == 3 }
        #expect(!first.closed)
        first.pings[0](true)
        try await wait { test.sockets[1].closed }
        #expect(!first.closed)
        #expect(connection.state == .connected)
    }

    @Test func framesArrivingAfterAPingKeepTheSocketWhileItsPongIsQueued() async throws {
        let test = try TestConnection()
        defer { test.cleanUp() }
        let connection = test.connection
        connection.heartbeatInterval = .seconds(60)
        connection.pingTimeout = .milliseconds(60)
        connection.appResumed()
        try await wait { test.sockets.count == 1 }
        let first = test.sockets[0]
        first.hello()
        try await wait { connection.state == .connected }
        // The pong never comes, but history keeps arriving.
        connection.appEnteredBackground()
        connection.appResumed()
        try #require(first.pings.count == 1)
        for _ in 0..<6 {
            first.sessions(a: 1, b: 1)
            try await Task.sleep(for: .milliseconds(15))
        }
        try await Task.sleep(for: .milliseconds(60))
        #expect(!first.closed)
        #expect(test.sockets.count == 1)
        #expect(connection.state == .connected)

        // Silence after a ping still means a dead socket.
        connection.appEnteredBackground()
        connection.appResumed()
        try await wait { test.sockets.count == 2 }
        #expect(!first.closed)
    }

    @Test func whenThePairedNameFailsTheMacsTailscaleAddressIsTried() async throws {
        let test = try TestConnection()
        defer { test.cleanUp() }
        let connection = test.connection
        connection.appResumed()
        try await wait { test.sockets.count == 1 }
        #expect(test.sockets[0].url?.host() == "test.invalid")
        test.sockets[0].push(#"{"type":"hello","protocol":1,"daemon_version":"test","device_id":"test","host":"Test Mac","tailscale_urls":["ws://100.101.102.103:4719/v1/ws","ws://192.168.1.2:4719/v1/ws"]}"#)
        try await wait { connection.state == .connected }
        test.sockets[0].close()
        // The name is tried again first and fails before hello; then the address.
        try await wait(timeout: .seconds(4)) { test.sockets.count == 2 }
        #expect(test.sockets[1].url?.host() == "test.invalid")
        test.sockets[1].close()
        try await wait { test.sockets.count == 3 }
        #expect(test.sockets[2].url?.absoluteString == "ws://100.101.102.103:4719/v1/ws")
        test.sockets[2].hello()
        try await wait { connection.state == .connected }
        // iOS refuses plain HTTP to the bare address: uploads and decks use the name.
        let creds = try #require(connection.credentials)
        #expect(connection.httpBase(creds).host() == "test.invalid")
        // It worked by address: next time that goes first.
        test.sockets[2].close()
        try await wait(timeout: .seconds(4)) { test.sockets.count == 4 }
        #expect(test.sockets[3].url?.absoluteString == "ws://100.101.102.103:4719/v1/ws")
    }

    @Test func pathChangesDoNotRestartAnAttemptInFlight() async throws {
        let test = try TestConnection()
        defer { test.cleanUp() }
        let connection = test.connection
        connection.appResumed()
        try await wait { test.sockets.count == 1 }
        // Still waiting for hello: a flapping network must not restart the attempt.
        for _ in 0..<5 { connection.networkPathChanged() }
        try await Task.sleep(for: .milliseconds(50))
        #expect(test.sockets.count == 1)
        #expect(!test.sockets[0].closed)
        test.sockets[0].hello()
        try await wait { connection.state == .connected }
    }

    @Test func pathChangeWhileConnectedKeepsAHealthySocket() async throws {
        let test = try TestConnection()
        defer { test.cleanUp() }
        let connection = test.connection
        connection.heartbeatInterval = .seconds(60)
        connection.appResumed()
        try await wait { test.sockets.count == 1 }
        let first = test.sockets[0]
        first.hello()
        try await wait { connection.state == .connected }
        for _ in 0..<5 { connection.networkPathChanged() }
        #expect(first.pings.count == 1) // one probe, not five
        first.pings[0](true)
        try await Task.sleep(for: .milliseconds(50))
        #expect(!first.closed)
        #expect(test.sockets.count == 1)
        #expect(connection.state == .connected)
    }

    @Test func pathChangeInterruptsBackoffAndOnlyShowsTroubleAfterTheGracePeriod() async throws {
        let test = try TestConnection()
        defer { test.cleanUp() }
        let connection = test.connection
        connection.troubleDelay = .milliseconds(250)
        connection.appResumed()
        try await wait { test.sockets.count == 1 }
        test.sockets[0].close()
        try await wait {
            if case .offline = connection.state { return true }
            return false
        }
        #expect(!connection.troubled)
        connection.networkPathChanged()
        try await wait(timeout: .milliseconds(500)) { test.sockets.count == 2 }
        #expect(connection.state == .connecting)
        try await wait { connection.troubled }
        test.sockets[1].hello()
        try await wait { connection.state == .connected }
        #expect(!connection.troubled)
    }

    @Test func coreSnapshotSubscribesAndEnrichesRowsInPlaceAcrossReconnect() async throws {
        let test = try TestConnection()
        defer { test.cleanUp() }
        let connection = test.connection
        let machines = Machines(offline: [connection])
        connection.watch("lead")
        connection.appResumed()
        try await wait { test.sockets.count == 1 }
        let first = test.sockets[0]
        #expect(first.enrichmentHeader == "1")
        first.hello()
        try await wait { connection.state == .connected }
        #expect(first.messages(of: "get_usage_queue").isEmpty)
        #expect(first.messages(of: "get_jobs").isEmpty)
        let rows = [
            stopSession("waiting", status: .waiting),
            stopSession("lead", status: .needsApproval),
        ]
        first.sessions(rows, core: true)
        try await wait { connection.sessionsLoaded && first.messages(of: "subscribe").count >= 1 }
        #expect(connection.approvalSessions.map(\.id) == ["lead"])
        #expect(connection.session("waiting")?.ownBranch == nil)
        #expect(first.messages(of: "subscribe").contains { $0["session"] as? String == "lead" })
        try await wait { first.messages(of: "get_jobs").count == 1 }

        let connectionOrder = connection.sessions.map(\.id)
        let machineOrder = machines.sessions.map(\.id)
        first.push(#"{"type":"sessions_enriched","sessions":[{"id":"waiting","own_branch":"topic","own_branch_repo":"/work/harbor"},{"id":"gone","own_branch":"unused"}]}"#)
        first.push(#"{"type":"sessions_enriched","checkout":{"waiting":{"cwd":"/work/harbor","peers":[{"id":"lead","agent":"claude"}]}}}"#)
        try await wait { machines.sessions.first { $0.id == "waiting" }?.checkoutActivity != nil }
        #expect(connection.sessions.map(\.id) == connectionOrder)
        #expect(machines.sessions.map(\.id) == machineOrder)
        #expect(connection.session("waiting")?.ownBranch == "topic")
        #expect(connection.session("waiting")?.checkoutActivity?.peers.map(\.id) == ["lead"])
        #expect(connection.session("gone") == nil)
        #expect(connection.approvalSessions.map(\.id) == ["lead"])

        connection.networkPathChanged()
        try #require(first.pings.count == 1)
        first.pings[0](false)
        try await wait { test.sockets.count == 2 }
        let second = test.sockets[1]
        second.hello()
        second.sessions(rows, core: true)
        try await wait { connection.sessionsLoaded && !second.messages(of: "subscribe").isEmpty }
        #expect(connection.session("waiting")?.ownBranch == "topic")
        #expect(connection.session("waiting")?.checkoutActivity != nil)
        second.push(#"{"type":"sessions_enriched","sessions":[{"id":"waiting"}],"checkout":{}}"#)
        try await wait { connection.session("waiting")?.ownBranch == nil }
        #expect(connection.session("waiting")?.checkoutActivity == nil)
        #expect(connection.sessions.map(\.id) == connectionOrder)
    }

    @Test func reconnectResumesBothTimelinesAndSendsOnlyPromptsStillPending() async throws {
        let test = try TestConnection()
        defer { test.cleanUp() }
        let connection = test.connection
        connection.watch("a")
        connection.watch("b")
        connection.appResumed()
        try await wait { test.sockets.count == 1 }
        let first = test.sockets[0]
        first.hello()
        first.sessions(a: 1, b: 2)
        try await wait { first.messages(of: "subscribe").count == 2 }
        first.push(Self.replay("a", events: [Self.event("a", 1, "a1")]))
        first.push(Self.replay("b", events: [Self.event("b", 1, "b1"), Self.event("b", 2, "b2")]))
        first.subscribed("a", at: 1)
        first.subscribed("b", at: 2)
        let a = connection.timeline(for: "a")
        let b = connection.timeline(for: "b")
        try await wait { a.isLive && b.isLive }

        #expect(connection.sendPrompt(session: "a", text: "Arrived before disconnect"))
        let arrived = try #require(a.pending.first?.wireId)
        #expect(first.commands(of: "send_prompt").count == 1)
        first.fail()
        try await wait { !a.isLive && !b.isLive }
        #expect(connection.sendPrompt(session: "a", text: "Written offline"))
        let offline = try #require(a.pending.last?.wireId)

        try await wait { test.sockets.count == 2 }
        let second = test.sockets[1]
        second.hello()
        second.sessions(a: 4, b: 3)
        try await wait { second.messages(of: "subscribe").count == 2 }
        for (session, cursor) in [("a", 1), ("b", 2)] {
            let frame = try #require(second.messages(of: "subscribe").first { $0["session"] as? String == session })
            #expect(frame["since_seq"] as? Int == cursor)
            #expect(frame["tail"] == nil)
        }

        let accepted = Self.event("a", 2, "Arrived before disconnect", promptID: arrived)
        let overlap = Self.event("a", 3, "a3")
        second.push(Self.replay("a", events: [accepted, overlap]))
        second.subscribed("a", at: 3)
        second.subscribed("a", at: 3)
        second.push(Self.live(overlap))
        second.push(Self.live(Self.event("a", 4, "a4")))
        second.push(Self.replay("b", events: [Self.event("b", 3, "b3")]))
        second.subscribed("b", at: 3)
        try await wait { a.lastSeq == 4 && b.isLive }

        let sent = second.commands(of: "send_prompt")
        #expect(sent.count == 1)
        #expect(sent.first?["id"] as? String == offline)
        #expect(a.pending.map(\.wireId) == [offline])
        #expect(a.items.count == 4)
        #expect(b.lastSeq == 3)
        #expect(b.items.count == 3)

        let reopened = DaemonConnection(credentials: test.credentials, outboxDefaults: test.defaults,
                                        eventCache: test.cache)
        #expect(reopened.existingTimeline(for: "a")?.pending.first?.wireId == offline)
        #expect(reopened.existingTimeline(for: "a")?.pending.first?.unconfirmed == true)
        second.push(#"{"type":"prompt_queued","session":"a","text":"Written offline","position":1,"id":"\#(offline)"}"#)
        try await wait { a.pending.first?.queued == true }
        #expect(test.defaults.data(forKey: "outbox-\(test.credentials.deviceId)") == nil)
    }

    @Test func refusedPromptSurvivesOlderMatchingHistoryAndRequiresRetryAfterRelaunch() async throws {
        let test = try TestConnection()
        defer { test.cleanUp() }
        let first = test.connection
        first.watch("a")
        first.connect()
        try await wait { test.sockets.count == 1 }
        let socket = test.sockets[0]
        socket.hello()
        socket.sessions(a: 0, b: 0)
        try await wait { socket.messages(of: "subscribe").count == 1 }
        socket.subscribed("a", at: 0)
        try await wait { first.existingTimeline(for: "a")?.isLive == true }
        let id = try #require(first.sendTrackedPrompt(session: "a", text: "continue"))
        #expect(socket.commands(of: "send_prompt").compactMap { $0["id"] as? String } == [id.uuidString])
        let refusal = "Not allowed: workspace access changed."
        socket.push(#"{"type":"error","id":"\#(id.uuidString)","message":"\#(refusal)"}"#)
        try await wait { first.existingTimeline(for: "a")?.pending.first?.failed == refusal }
        first.disconnect()

        let replay = TestSocket()
        let reopened = DaemonConnection(credentials: test.credentials, outboxDefaults: test.defaults,
                                        eventCache: test.cache, makeSocket: { _ in replay })
        defer { reopened.disconnect() }
        let timeline = try #require(reopened.existingTimeline(for: "a"))
        #expect(timeline.pending.first?.failed == refusal)
        reopened.watch("a")
        reopened.connect()
        replay.hello()
        replay.sessions(a: 1, b: 0)
        try await wait { replay.messages(of: "subscribe").count == 1 }
        replay.push(Self.replay("a", events: [Self.event("a", 1, "continue")]))
        replay.subscribed("a", at: 1)
        try await wait { timeline.isLive && timeline.lastSeq == 1 }
        #expect(timeline.pending.first?.id == id)
        #expect(timeline.pending.first?.failed == refusal)
        #expect(replay.commands(of: "send_prompt").isEmpty)

        #expect(reopened.retryPrompt(session: "a", id))
        let retried = replay.commands(of: "send_prompt")
        #expect(retried.count == 1)
        #expect(retried.first?["id"] as? String == id.uuidString)
    }

    /// A watched, live session "a". `windows`: a Mac with history pages.
    private func liveSession(_ test: TestConnection, windows: Bool = true, first: Int = 1) async throws
        -> (TestSocket, SessionTimeline) {
        let connection = test.connection
        connection.heartbeatInterval = .milliseconds(20)
        connection.connect()
        try await wait { test.sockets.count == 1 }
        let socket = test.sockets[0]
        let extra = windows ? #","history_windows_supported":true,"live_check_supported":true"# : ""
        socket.push(#"{"type":"hello","protocol":1,"daemon_version":"test","device_id":"test","host":"Test Mac"\#(extra)}"#)
        socket.sessions(a: 0, b: 0)
        try await wait { connection.sessionsLoaded }
        connection.watch("a")
        try await wait { socket.messages(of: "subscribe").count == 1 }
        if windows {
            socket.push(#"{"type":"history_window","session":"a","window_from_seq":1,"last_seq":0,"events":[],"complete":true}"#)
        } else {
            socket.subscribed("a", at: 0)
        }
        let timeline = connection.timeline(for: "a")
        try await wait { timeline.isLive }
        if first > 0 {
            socket.push(Self.live(Self.event("a", first, "one")))
            try await wait { timeline.lastSeq == UInt64(first) }
        }
        return (socket, timeline)
    }

    private static func page(_ before: Int, next: Int, _ events: [String]) -> String {
        #"{"type":"history_page","session":"a","before_seq":\#(before),"next_before_seq":\#(next),"events":[\#(events.joined(separator: ","))]}"#
    }

    private static func permission(_ seq: Int, _ request: String) -> String {
        #"{"session":"a","seq":\#(seq),"at_ms":\#(seq),"source":"hook","kind":{"type":"permission_requested","request":"\#(request)","tool":{"name":"Bash","kind":"execute","title":"ls","input":{}},"options":[]}}"#
    }

    private static func heads(_ last: Int, open: [(String, Int)] = []) -> String {
        let requests = open.map { #"{"session":"a","request":"\#($0.0)","seq":\#($0.1)}"# }.joined(separator: ",")
        return #"{"type":"live_heads","heads":[{"session":"a","last_seq":\#(last),"open_requests":[\#(requests)]}]}"#
    }

    private func pages(_ socket: TestSocket) -> [[Int]] {
        socket.messages(of: "get_history_page").map { [$0["before_seq"] as? Int ?? 0, $0["limit"] as? Int ?? 0] }
    }

    @Test(arguments: [true, false])
    func aMissingLiveEventIsAskedForAgainWithoutReconnecting(arrives: Bool) async throws {
        let test = try TestConnection()
        defer { test.cleanUp() }
        let (socket, timeline) = try await liveSession(test)

        socket.push(Self.live(Self.event("a", 3, "three")))
        try await wait { !pages(socket).isEmpty }
        #expect(pages(socket) == [[3, 1]])
        #expect(timeline.lastSeq == 1 && timeline.isLive)

        socket.push(Self.page(3, next: 2, arrives ? [Self.event("a", 2, "two")] : []))
        try await wait { timeline.lastSeq == 3 }
        #expect(timeline.historyIncomplete == !arrives)

        socket.push(Self.live(Self.event("a", 4, "four")))
        try await wait { timeline.lastSeq == 4 }
        #expect(socket.messages(of: "subscribe").count == 1 && pages(socket).count == 1)
        #expect(test.sockets.count == 1 && !socket.closed)
    }

    @Test(arguments: [true, false])
    func theFirstEventOfAnEmptyConversationCanBeRecovered(laterEvent: Bool) async throws {
        let test = try TestConnection()
        defer { test.cleanUp() }
        let (socket, timeline) = try await liveSession(test, first: 0)

        if laterEvent {
            socket.push(Self.live(Self.event("a", 2, "two")))
        } else {
            test.connection.appResumed()
            try await wait { !socket.pings.isEmpty }
            socket.pings.last?(true)
            try await wait { !socket.messages(of: "check_live").isEmpty }
            socket.push(Self.heads(1))
        }
        try await wait { !pages(socket).isEmpty }
        #expect(pages(socket) == [[2, 1]])
        #expect(timeline.lastSeq == 0)
        socket.push(Self.page(2, next: 1, [Self.event("a", 1, "one")]))
        try await wait { timeline.lastSeq == (laterEvent ? 2 : 1) }
        #expect(!timeline.historyIncomplete)
    }

    @Test(arguments: [true, false])
    func aRepairWithNoAnswerGivesUp(windows: Bool) async throws {
        let test = try TestConnection()
        defer { test.cleanUp() }
        test.connection.repairTimeout = .milliseconds(100)
        let (socket, timeline) = try await liveSession(test, windows: windows)

        socket.push(Self.live(Self.event("a", 3, "three")))
        try await wait { timeline.lastSeq == 3 }
        #expect(timeline.historyIncomplete)
        socket.push(Self.live(Self.event("a", 4, "four")))
        try await wait { timeline.lastSeq == 4 }
        #expect(!socket.closed)
    }

    @Test func aLongGapIsFetchedInBoundedPages() async throws {
        let test = try TestConnection()
        defer { test.cleanUp() }
        let (socket, timeline) = try await liveSession(test)

        socket.push(Self.live(Self.event("a", 200, "later")))
        try await wait { !pages(socket).isEmpty }
        #expect(pages(socket) == [[130, 128]])
        socket.push(Self.page(130, next: 2, (2..<130).map { Self.event("a", $0, "e") }))
        try await wait { pages(socket).count == 2 }
        #expect(timeline.lastSeq == 129)
        #expect(pages(socket).last == [200, 70])
        // Cut to size: the lower part is asked for next.
        socket.push(Self.page(200, next: 160, (160..<200).map { Self.event("a", $0, "e") }))
        try await wait { pages(socket).count == 3 }
        #expect(pages(socket).last == [160, 30])
        socket.push(Self.page(160, next: 130, (130..<160).map { Self.event("a", $0, "e") }))
        try await wait { timeline.lastSeq == 200 }
        #expect(!timeline.historyIncomplete && socket.messages(of: "subscribe").count == 1)
    }

    @Test func aRepairedHistoryStaysOnDisk() async throws {
        let test = try TestConnection(cacheLimit: 1 << 20)
        defer { test.cleanUp() }
        let (socket, timeline) = try await liveSession(test)

        socket.push(Self.live(Self.event("a", 3, "three")))
        try await wait { !pages(socket).isEmpty }
        socket.push(Self.page(3, next: 2, [Self.event("a", 2, "two")]))
        socket.push(Self.live(Self.event("a", 4, "four")))
        try await wait { timeline.lastSeq == 4 }
        let key = SessionEventCache.Key(machine: test.credentials.deviceId, session: "a")
        var stored = await test.cache.load(key)
        for _ in 0..<100 where stored.head != 4 {
            try await Task.sleep(for: .milliseconds(10))
            stored = await test.cache.load(key)
        }
        #expect(stored.head == 4)
        #expect(stored.events.map(\.seq) == [1, 2, 3, 4])
    }

    @Test func theLiveCheckFindsAMissingLastEvent() async throws {
        let test = try TestConnection()
        defer { test.cleanUp() }
        let (socket, timeline) = try await liveSession(test)

        // Coming back to the app pings, and the pong asks where things stand.
        test.connection.appResumed()
        try await wait { !socket.pings.isEmpty }
        socket.pings.last?(true)
        try await wait { !socket.messages(of: "check_live").isEmpty }
        #expect(socket.messages(of: "check_live").first?["sessions"] as? [String] == ["a"])
        socket.push(Self.heads(1))
        socket.push(Self.heads(2))
        try await wait { !pages(socket).isEmpty }
        #expect(pages(socket) == [[3, 1]])
        socket.push(Self.page(3, next: 2, [Self.event("a", 2, "two")]))
        try await wait { timeline.lastSeq == 2 }
        #expect(!timeline.historyIncomplete)
    }

    @Test func aMissingCardIsAddedWithoutReloadingAndAClosedOneRetired() async throws {
        let test = try TestConnection()
        defer { test.cleanUp() }
        let (socket, timeline) = try await liveSession(test)

        socket.push(Self.live(Self.permission(2, "stale")))
        try await wait { timeline.hasPermission("stale") }
        // 3 can't be had; "lost" was asked in it.
        socket.push(Self.live(Self.event("a", 4, "four")))
        try await wait { !pages(socket).isEmpty }
        socket.push(Self.page(4, next: 3, []))
        try await wait { timeline.lastSeq == 4 }
        #expect(timeline.historyIncomplete)
        let rows = timeline.items.count

        socket.push(Self.heads(4, open: [("lost", 3)]))
        try await wait { pages(socket).count == 2 }
        #expect(pages(socket).last == [4, 1])
        #expect(timeline.openPermissions.isEmpty)
        socket.push(Self.page(4, next: 3, [Self.permission(3, "lost")]))
        try await wait { timeline.openPermissions.map(\.request) == ["lost"] }
        #expect(timeline.items.count == rows + 1 && timeline.isLive)
        #expect(socket.messages(of: "subscribe").count == 1)
    }

    @Test func theLiveCheckCoversMoreSessionsThanOneMessage() async throws {
        let test = try TestConnection()
        defer { test.cleanUp() }
        let (socket, _) = try await liveSession(test)
        for n in 0..<70 {
            test.connection.timeline(for: "s\(n)").isLive = true
        }
        test.connection.appResumed()
        try await wait { !socket.pings.isEmpty }
        socket.pings.last?(true)
        try await wait { socket.messages(of: "check_live").count == 2 }
        let sizes = socket.messages(of: "check_live").map { ($0["sessions"] as? [String])?.count }
        #expect(sizes == [64, 7])
    }

    @Test(arguments: [false, true], [false, true])
    func onlinePromptKeepsAnUnwatchedSubscriptionThroughItsOutcome(watchDuringSend: Bool,
                                                                    refusesPrompt: Bool) async throws {
        let test = try TestConnection()
        defer { test.cleanUp() }
        let connection = test.connection
        connection.connect()
        try await wait { test.sockets.count == 1 }
        let socket = test.sockets[0]
        socket.hello(historyWindows: true)
        socket.sessions(a: 0, b: 0)
        try await wait { connection.state == .connected && connection.sessionsLoaded }
        #expect(connection.existingTimeline(for: "a") == nil)

        let id = try #require(connection.sendTrackedPrompt(session: "a", text: "Reply from Brief"))
        let timeline = try #require(connection.existingTimeline(for: "a"))
        #expect(timeline.pending.first?.id == id && timeline.pending.first?.outbox == true)
        #expect(socket.commands(of: "send_prompt").isEmpty)

        try await wait { socket.messages(of: "subscribe").count == 1 }
        let subscription = try #require(socket.messages(of: "subscribe").first)
        #expect(subscription["session"] as? String == "a")
        #expect(subscription["background"] == nil)
        socket.subscribed("a", at: 0)
        socket.subscribed("a", at: 0)
        try await wait { timeline.isLive }
        #expect(timeline.pending.first?.outbox == false)
        #expect(socket.commands(of: "send_prompt").compactMap { $0["id"] as? String } == [id.uuidString])
        #expect(BriefReplyStatus(pending: timeline.pending.first)?.label == "Sending…")

        if watchDuringSend { connection.watch("a") }
        socket.updateSession("a", updatedMs: 1)
        try await wait { connection.session("a")?.updatedMs == 1 }
        #expect(socket.messages(of: "unsubscribe").isEmpty)

        if refusesPrompt {
            socket.push(#"{"type":"error","id":"\#(id.uuidString)","message":"session ended"}"#)
            try await wait { timeline.pending.first?.failed == "session ended" }
            #expect(BriefReplyStatus(pending: timeline.pending.first)?.label == "Not sent: session ended")
        } else {
            socket.push(#"{"type":"prompt_queued","session":"a","text":"Reply from Brief","position":1,"id":"\#(id.uuidString)"}"#)
            try await wait { timeline.pending.first?.queued == true }
            #expect(timeline.isLive)
            let echo = Self.event("a", 1, "Reply from Brief", promptID: id.uuidString)
            socket.push(Self.live(echo))
            try await wait { timeline.pending.isEmpty }
        }

        #expect(timeline.isLive == watchDuringSend)
        #expect(socket.messages(of: "unsubscribe").compactMap { $0["session"] as? String }
                == (watchDuringSend ? [] : ["a"]))
        if watchDuringSend { connection.unwatch("a") }
    }

    @Test(arguments: [false, true])
    func watchOwnersSurviveRemovalAndResharing(useSnapshot: Bool) async throws {
        let test = try TestConnection()
        defer { test.cleanUp() }
        let connection = test.connection
        let others = (1...13).map { "other-\($0)" }
        let otherRows = others.map { TestSocket.sessionRow($0) }
        let allRows = [TestSocket.sessionRow("a")] + otherRows
        connection.watch("a")
        connection.connect()
        try await wait { test.sockets.count == 1 }
        let socket = test.sockets[0]
        socket.hello()
        socket.sessions(allRows)
        func messagesForA(_ type: String) -> Int {
            socket.messages(of: type).filter { $0["session"] as? String == "a" }.count
        }
        func fillRecents() {
            for other in others {
                connection.watch(other)
                connection.unwatch(other)
            }
        }
        let timeline = try #require(connection.existingTimeline(for: "a"))
        try await wait { messagesForA("subscribe") == 1 }
        socket.subscribed("a", at: 0)
        try await wait { timeline.isLive }

        if useSnapshot { socket.sessions(otherRows) }
        else { socket.push(#"{"type":"session_removed","id":"a"}"#) }
        try await wait { connection.session("a") == nil && !timeline.isLive }
        let removals = messagesForA("unsubscribe")

        if useSnapshot { socket.sessions(allRows) }
        else { socket.updateSession("a") }
        try await wait { messagesForA("subscribe") == 2 }
        socket.subscribed("a", at: 0)
        try await wait { timeline.isLive }

        connection.watch("a") // A second view mounts after the session is re-shared.
        connection.unwatch("a") // The original view closes.
        fillRecents()
        #expect(timeline.isLive)
        #expect(messagesForA("unsubscribe") == removals)

        connection.unwatch("a")
        fillRecents()
        #expect(!timeline.isLive)
        #expect(messagesForA("unsubscribe") == removals + 1)
    }

    @Test func newestWindowIsLiveBeforeFetchingEarlierAndReopenUsesTheCachedHead() async throws {
        let test = try TestConnection(cacheLimit: 256 * 1024)
        defer { test.cleanUp() }
        let connection = test.connection
        let key = SessionEventCache.Key(machine: test.credentials.deviceId, session: "a")
        connection.preload(["b", "a"])
        connection.watch("a")
        connection.watch("a")
        connection.unwatch("a") // One of two views closed; keep the other one's foreground watch.
        connection.connect()
        try await wait { test.sockets.count == 1 }
        let socket = test.sockets[0]
        socket.hello(historyWindows: true)
        socket.sessions(a: 4, b: 0)
        try await wait { socket.messages(of: "subscribe").count == 2 }
        let visible = try #require(socket.messages(of: "subscribe").first { $0["session"] as? String == "a" })
        let background = try #require(socket.messages(of: "subscribe").first { $0["session"] as? String == "b" })
        #expect(visible["tail"] as? Int == 96 && visible["background"] == nil)
        #expect(background["background"] as? Bool == true)

        let a3 = Self.event("a", 3, "newest")
        let a4 = Self.event("a", 4, "last")
        socket.push(#"{"type":"history_window","session":"a","window_from_seq":3,"last_seq":4,"complete":true,"events":[\#(a3),\#(a4)]}"#)
        let timeline = connection.timeline(for: "a")
        try await wait { timeline.isLive }
        #expect(timeline.items.map(\.id) == ["3", "4"])
        #expect(timeline.historyBefore == 3)
        #expect(socket.messages(of: "get_history_page").isEmpty)

        socket.push(Self.live(Self.event("a", 5, "live")))
        try await wait { timeline.lastSeq == 5 }
        var saved = await test.cache.load(key)
        let deadline = ContinuousClock.now + .seconds(2)
        while saved.head != 5, ContinuousClock.now < deadline {
            try await Task.sleep(for: .milliseconds(5))
            saved = await test.cache.load(key)
        }
        #expect(saved.head == 5 && saved.before == 3)

        let reopenedSocket = TestSocket()
        let reopened = DaemonConnection(credentials: test.credentials, outboxDefaults: test.defaults,
                                        eventCache: test.cache, makeSocket: { _ in reopenedSocket })
        defer { reopened.disconnect() }
        reopened.watch("a")
        reopened.connect()
        reopenedSocket.hello(historyWindows: true)
        reopenedSocket.sessions(a: 5, b: 0)
        try await wait { reopenedSocket.messages(of: "subscribe").count == 1 }
        let resume = try #require(reopenedSocket.messages(of: "subscribe").first)
        #expect(resume["since_seq"] as? Int == 5 && resume["tail"] as? Int == 0)
        let restored = reopened.timeline(for: "a")
        #expect(restored.loaded && restored.historyBefore == 3)
        reopenedSocket.subscribed("a", at: 5)
        try await wait { reopenedSocket.messages(of: "get_history_page").count == 1 }
        #expect(reopenedSocket.messages(of: "get_history_page").first?["before_seq"] as? Int == 3)
        let a1 = Self.event("a", 1, "first")
        let a2 = Self.event("a", 2, "second")
        reopenedSocket.push(#"{"type":"history_page","session":"a","before_seq":3,"next_before_seq":1,"events":[\#(a1),\#(a2)]}"#)
        try await wait { restored.historyBefore == nil }
        #expect(restored.items.map(\.id) == ["1", "2", "3", "4", "5"])
        #expect(restored.isLive && restored.lastSeq == 5)
    }

    /// An edit made as the connection drops, or whose answer never came, isn't lost.
    @Test(arguments: [false, true])
    func pushLevelsReachTheMacAfterADroppedConnection(sentBeforeTheDrop: Bool) async throws {
        let test = try TestConnection()
        defer { test.cleanUp() }
        let connection = test.connection
        let hello = #"{"type":"hello","protocol":1,"daemon_version":"test","device_id":"test","host":"Test Mac","push_levels_supported":true}"#
        connection.connect()
        try await wait { test.sockets.count == 1 }
        test.sockets[0].push(hello)
        test.sockets[0].push(#"{"type":"push_plan"}"#)
        try await wait { connection.pushPlan != nil }

        var edit = PushPlan(times: ["18:00", "09:00"])
        edit.set(.jobs, to: .roundUp)
        if sentBeforeTheDrop { connection.setPushLevels(edit) }
        connection.disconnect()
        if !sentBeforeTheDrop { connection.setPushLevels(edit) }
        #expect(test.sockets[0].messages(of: "set_push_levels").count == (sentBeforeTheDrop ? 1 : 0))
        #expect(connection.unconfirmedPushPlan == edit, "what the sheet shows until the Mac has it")

        connection.connect()
        try await wait { test.sockets.count == 2 }
        test.sockets[1].push(hello)
        try await wait { test.sockets[1].messages(of: "set_push_levels").count == 1 }
        let sent = try #require(test.sockets[1].messages(of: "set_push_levels").first)
        #expect(sent["levels"] as? [String: String] == ["jobs": "round_up"])
        #expect(sent["times"] as? [String] == ["18:00", "09:00"])
        // First the answer to what the Mac had, then to the edit.
        test.sockets[1].push(#"{"type":"push_plan"}"#)
        try await wait { connection.pushPlan?.usesRoundUp == false }
        #expect(connection.unconfirmedPushPlan == edit)
        test.sockets[1].push(#"{"type":"push_plan","levels":{"jobs":"round_up"},"times":["09:00","18:00"]}"#)
        try await wait { connection.unconfirmedPushPlan == nil }
        #expect(connection.pushPlan?.level(.jobs) == .roundUp)
    }

    @Test func offlineApprovalReportsFailureAndAnInterruptedSendIsUnconfirmed() async throws {
        let test = try TestConnection()
        defer { test.cleanUp() }
        let connection = test.connection
        #expect(!connection.resolvePermission(session: "a", request: "r1", option: "allow"))
        #expect(connection.lastError?.contains("wasn't sent") == true)
        connection.lastError = nil

        connection.watch("a")
        connection.appResumed()
        try await wait { test.sockets.count == 1 }
        let first = test.sockets[0]
        first.hello()
        first.sessions(a: 0, b: 0)
        try await wait { first.messages(of: "subscribe").count == 1 }
        first.subscribed("a", at: 0)
        let timeline = connection.timeline(for: "a")
        try await wait { timeline.isLive }

        var confirmedAnswerFailed = false
        let sentFirstAnswer = connection.resolvePermission(session: "a", request: "r0", option: "allow",
                                                           failed: { confirmedAnswerFailed = true })
        #expect(sentFirstAnswer)
        first.push(Self.live(#"""
            {"session":"a","seq":1,"at_ms":1,"source":"daemon","kind":{
              "type":"permission_resolved","request":"r0",
              "outcome":{"outcome":"selected","option":"allow","kind":"allow_once"},
              "by":{"by":"phone","device":"test"}
            }}
            """#))
        try await wait { timeline.lastSeq == 1 }

        var failed = false
        let sentSecondAnswer = connection.resolvePermission(session: "a", request: "r1", option: "allow",
                                                            failed: { failed = true })
        #expect(sentSecondAnswer)
        #expect(first.commands(of: "resolve_permission").count == 2)
        connection.networkPathChanged()
        try #require(first.pings.count == 1)
        first.pings[0](false)
        try await wait { test.sockets.count == 2 }
        #expect(!failed)
        test.sockets[1].hello()
        try await wait { failed && test.sockets[1].wrote }
        #expect(!confirmedAnswerFailed)
        #expect(failed)
        #expect(connection.lastError?.contains("Couldn't confirm") == true)
        #expect(test.sockets[1].commands(of: "resolve_permission").isEmpty)
    }

    private func wait(timeout: Duration = .seconds(2), until condition: () -> Bool) async throws {
        let deadline = ContinuousClock.now + timeout
        while !condition(), ContinuousClock.now < deadline {
            try await Task.sleep(for: .milliseconds(5))
        }
        try #require(condition())
    }

    private static func event(_ session: String, _ seq: Int, _ text: String, promptID: String? = nil) -> String {
        let prompt = promptID.map { #","prompt_id":"\#($0)""# } ?? ""
        let origin = promptID == nil ? "terminal" : "remote"
        return #"{"session":"\#(session)","seq":\#(seq),"at_ms":\#(seq),"source":"hook","kind":{"type":"user_message","text":"\#(text)","origin":{"from":"\#(origin)"}\#(prompt)}}"#
    }

    private static func replay(_ session: String, events: [String]) -> String {
        #"{"type":"events","session":"\#(session)","events":[\#(events.joined(separator: ","))]}"#
    }

    private static func live(_ event: String) -> String {
        #"{"type":"event","event":\#(event)}"#
    }
}

@MainActor
struct RequestShownTests {
    @Test func eachDisplayedRequestIsReportedOnceAndOnlyToAMacThatAsks() async throws {
        let test = try TestConnection()
        defer { test.cleanUp() }
        test.connection.connect()
        for _ in 0..<500 where test.sockets.isEmpty { try await Task.sleep(for: .milliseconds(10)) }
        let socket = try #require(test.sockets.first)

        // A Mac that doesn't know the message would answer with an error.
        socket.hello()
        for _ in 0..<500 where test.connection.state != .connected { try await Task.sleep(for: .milliseconds(10)) }
        test.connection.reportShown(session: "S", request: "r-1")
        #expect(socket.messages(of: "request_shown").isEmpty)

        socket.push(#"{"type":"hello","protocol":1,"daemon_version":"test","device_id":"test","host":"Test Mac","request_shown_supported":true}"#)
        for _ in 0..<500 where !test.connection.requestShownSupported { try await Task.sleep(for: .milliseconds(10)) }
        // The card and the waiting bar, each drawn more than once.
        for _ in 0..<3 { test.connection.reportShown(session: "S", request: "r-1") }
        test.connection.reportShown(session: "S", request: "r-2")

        let sent = socket.messages(of: "request_shown")
        #expect(sent.map { $0["id"] as? String } == ["r-1", "r-2"])
        #expect(sent.allSatisfy { $0["session"] as? String == "S" })
    }
}

/// `app_health`: the app tells a Mac that asks which build it is and how its
/// connection has been, for the Mac's health score per build (`styr builds`).
@MainActor
struct BuildHealthTests {
    @Test func theBuildAndTheForegroundAreReportedOnlyToAMacThatAsks() async throws {
        let test = try TestConnection()
        defer { test.cleanUp() }
        // The start before this one ended early.
        LaunchWatch(defaults: test.defaults, settleAfter: nil).begin(build: AppBuildInfo.current.id)
        let watch = LaunchWatch(defaults: test.defaults, settleAfter: nil)
        test.connection.launchWatch = watch
        // No ping decides anything here.
        test.connection.pingTimeout = .seconds(60)
        test.connection.connect()
        for _ in 0..<500 where test.sockets.isEmpty { try await Task.sleep(for: .milliseconds(10)) }
        let socket = try #require(test.sockets.first)

        // A Mac that doesn't know the message would answer with an error.
        socket.hello()
        for _ in 0..<500 where test.connection.state != .connected { try await Task.sleep(for: .milliseconds(10)) }
        test.connection.appEnteredBackground()
        #expect(socket.messages(of: "app_health").isEmpty)
        #expect(watch.failures(of: AppBuildInfo.current.id) == 1)

        // The report doesn't leave the phone: the failed start is not forgotten.
        let asks = #"{"type":"hello","protocol":1,"daemon_version":"test","device_id":"test","host":"Test Mac","build_health_supported":true}"#
        socket.refusesWrites = true
        socket.push(asks)
        for _ in 0..<500 where !test.connection.buildHealthSupported { try await Task.sleep(for: .milliseconds(10)) }
        try await Task.sleep(for: .milliseconds(100))
        #expect(socket.messages(of: "app_health").isEmpty)
        #expect(watch.failures(of: AppBuildInfo.current.id) == 1)

        // The next hello's report says it again, the launch too.
        socket.refusesWrites = false
        socket.push(asks)
        for _ in 0..<500 where socket.messages(of: "app_health").isEmpty { try await Task.sleep(for: .milliseconds(10)) }
        let first = try #require(socket.messages(of: "app_health").first)
        let build = try #require(first["build"] as? [String: Any])
        let uuids = try #require(build["uuids"] as? [String])
        #expect(!uuids.isEmpty && uuids.allSatisfy { UUID(uuidString: $0) != nil })
        #expect(uuids == AppBuildInfo.current.uuids)
        #expect((build["platform"] as? String)?.isEmpty == false)
        #expect(build["version"] is String && build["number"] is String && build["built"] is String)
        #expect(first["foreground"] as? Bool == false)
        #expect(first["launch"] as? Bool == true)
        #expect(first["launch_failures"] as? Int == 1)
        #expect(first["reconnect_ms"] == nil && first["heartbeat_misses"] == nil)
        // Sent: the Mac has it now.
        for _ in 0..<500 where watch.failures(of: AppBuildInfo.current.id) != 0 { try await Task.sleep(for: .milliseconds(10)) }
        #expect(watch.failures(of: AppBuildInfo.current.id) == 0)

        // Coming back and leaving again say only that.
        test.connection.appResumed()
        test.connection.appEnteredBackground()
        let sent = socket.messages(of: "app_health")
        #expect(sent.count == 3)
        #expect(sent.dropFirst().map { $0["foreground"] as? Bool } == [true, false])
        #expect(sent.dropFirst().allSatisfy { $0["build"] == nil && $0["launch"] == nil && $0["launch_failures"] == nil })
    }

    @Test func aStartThatEndedEarlyIsCountedForItsBuildUntilReported() throws {
        let suite = "BuildHealthTests.\(UUID().uuidString)"
        let defaults = try #require(UserDefaults(suiteName: suite))
        defer { defaults.removePersistentDomain(forName: suite) }
        func start(_ build: String) -> LaunchWatch {
            let watch = LaunchWatch(defaults: defaults, settleAfter: nil)
            // Asked more than once in one start: one start.
            watch.begin(build: build)
            watch.begin(build: build)
            return watch
        }
        // The first start never settled.
        #expect(start("A").failures(of: "A") == 0)
        let second = start("A")
        #expect(second.failures(of: "A") == 1)
        #expect(second.failures(of: "B") == 0)
        // One that settled is not a failure; the count waits for the Mac.
        second.settled()
        let third = start("A")
        #expect(third.failures(of: "A") == 1)
        third.reported(1)
        #expect(third.failures(of: "A") == 0)
        // Another build's unfinished start says nothing about this one.
        #expect(start("B").failures(of: "B") == 0)
        #expect(start("B").failures(of: "B") == 1)
    }

    @Test func everyFieldIsOptionalOnTheWire() throws {
        func wire(_ message: ClientMsg) throws -> [String: Any] {
            try #require(try JSONSerialization.jsonObject(with: JSONEncoder().encode(message)) as? [String: Any])
        }
        #expect(try wire(.appHealth()).keys.sorted() == ["type"])
        let build = AppBuild(version: "0.1.0", number: "1", commit: nil, uuids: ["1A2B3C4D-0000-0000-0000-000000000000"],
                             built: "2026-12-27T10:00:00Z", platform: "iPhone")
        #expect(build.id == "1A2B3C4D-0000-0000-0000-000000000000")
        let full = try wire(.appHealth(build: build, foreground: true, launch: true, reconnectMs: 1500,
                                       heartbeatMisses: 2, launchFailures: 1))
        #expect(full["type"] as? String == "app_health")
        #expect(full["foreground"] as? Bool == true && full["launch"] as? Bool == true)
        #expect(full["reconnect_ms"] as? Int == 1500)
        #expect(full["heartbeat_misses"] as? Int == 2 && full["launch_failures"] as? Int == 1)
        let sent = try #require(full["build"] as? [String: Any])
        #expect(sent["commit"] == nil)
        #expect(sent["uuids"] as? [String] == build.uuids)
        #expect(sent["version"] as? String == "0.1.0" && sent["number"] as? String == "1")
        #expect(sent["built"] as? String == build.built && sent["platform"] as? String == "iPhone")
    }
}

/// Racing routes to the Mac: the first claimed route to send hello is the
/// connection; the others never send or count as the phone being there.
@MainActor
struct RouteRaceTests {
    private nonisolated static let fingerprint = String(repeating: "ab", count: 32)
    private nonisolated static let address = "ws://100.101.102.103:4719/v1/ws"
    private nonisolated static let local = "wss://192.168.1.20:4720/v1/ws"

    private nonisolated static func twoRoutes(_ c: inout Credentials) {
        c.tailscaleURLs = [URL(string: Self.address)!]
    }

    private nonisolated static func threeRoutes(_ c: inout Credentials) {
        twoRoutes(&c)
        c.lanURLs = [URL(string: Self.local)!]
        c.lanCert = Self.fingerprint
    }

    /// A connection to a Mac whose last hello said it knows route probes.
    private func racing(_ routes: (inout Credentials) -> Void = Self.twoRoutes,
                        headStart: Duration = .milliseconds(20)) throws -> TestConnection {
        let test = try TestConnection(routes: routes)
        test.connection.routeProbesSupported = true
        test.connection.routeHeadStart = headStart
        return test
    }

    private func wait(timeout: Duration = .seconds(2), until condition: () -> Bool) async throws {
        let deadline = ContinuousClock.now + timeout
        while !condition(), ContinuousClock.now < deadline {
            try await Task.sleep(for: .milliseconds(5))
        }
        try #require(condition())
    }

    @Test func theOrderIsTheOldFallbackOrder() throws {
        var c = Credentials(wsURL: URL(string: "ws://mac.ts.net:4719/v1/ws")!, token: "t", deviceId: "d", host: "Mac")
        Self.threeRoutes(&c)
        let lan = LanRoute(credentials: c)
        let order = { (local: Bool, ip: Bool) in
            DaemonConnection.routeOrder(c, lan: lan, preferLocal: local, preferTailscaleIP: ip).map(\.url.absoluteString)
        }
        #expect(order(false, false) == ["ws://mac.ts.net:4719/v1/ws", Self.address, Self.local])
        #expect(order(false, true) == [Self.address, "ws://mac.ts.net:4719/v1/ws", Self.local])
        #expect(order(true, false) == [Self.local, "ws://mac.ts.net:4719/v1/ws", Self.address])
        let routes = DaemonConnection.routeOrder(c, lan: lan, preferLocal: false, preferTailscaleIP: false)
        #expect(routes.map(\.local) == [false, false, true])
        #expect(routes.map(\.timeout) == [nil, nil, 4])
        // No pinnable certificate: no local-network route at all.
        c.lanCert = nil
        #expect(DaemonConnection.routeOrder(c, lan: LanRoute(credentials: c), preferLocal: true,
                                            preferTailscaleIP: false).allSatisfy { !$0.local })
    }

    @Test func aLoneRouteIsAPlainConnection() async throws {
        let test = try racing { _ in }
        defer { test.cleanUp() }
        test.connection.appResumed()
        try await wait { test.sockets.count == 1 }
        #expect(test.sockets[0].probeHeader == nil)
        test.sockets[0].hello(routeProbes: true)
        try await wait { test.connection.state == .connected }
        #expect(!test.sockets[0].claimed)
    }

    @Test func aMacWithoutProbesGetsOneRouteAtATimeAsBefore() async throws {
        let test = try TestConnection(routes: Self.twoRoutes)
        defer { test.cleanUp() }
        let connection = test.connection
        connection.routeHeadStart = .milliseconds(10)
        connection.routeAnswerDeadline = .milliseconds(10)
        connection.appResumed()
        try await wait { test.sockets.count == 1 }
        // An older Mac would count every socket that reached it as the phone
        // being there: no second socket, no probe header, no deadline.
        try await Task.sleep(for: .milliseconds(100))
        #expect(test.sockets.count == 1)
        #expect(test.sockets[0].probeHeader == nil)
        test.sockets[0].fail()
        try await wait { test.sockets.count == 2 }
        #expect(test.sockets[1].url?.absoluteString == Self.address)
        #expect(test.sockets[1].probeHeader == nil)
        // Its hello says it knows probes now (it was updated): the next time, routes race.
        test.sockets[1].hello(routeProbes: true)
        try await wait { connection.state == .connected }
        #expect(connection.routeProbesSupported)
        connection.routeAnswerDeadline = .seconds(6)
        test.sockets[1].fail()
        try await wait(timeout: .seconds(3)) { test.sockets.count == 4 }
        #expect(test.sockets[2].url?.absoluteString == Self.address)
        #expect(test.sockets[2].probeHeader == "1" && test.sockets[3].probeHeader == "1")
        // And a hello without it (the Mac went back to an older build) stops that.
        test.sockets[3].routeReady()
        try await wait { test.sockets[3].claimed }
        test.sockets[3].hello()
        try await wait { connection.state == .connected }
        #expect(!connection.routeProbesSupported)
    }

    @Test func theAlternativeStartsAfterTheHeadStartAndTheFirstGreetedWins() async throws {
        let test = try racing(headStart: .milliseconds(80))
        defer { test.cleanUp() }
        let connection = test.connection
        connection.appResumed()
        try await wait { test.sockets.count == 1 }
        let name = test.sockets[0]
        #expect(name.url?.host() == "test.invalid")
        #expect(name.probeHeader == "1")
        // The preferred route has the head start to itself.
        try await Task.sleep(for: .milliseconds(30))
        #expect(test.sockets.count == 1)
        try await wait { test.sockets.count == 2 }
        let address = test.sockets[1]
        #expect(address.url?.absoluteString == Self.address)
        #expect(address.probeHeader == "1")

        address.routeReady()
        try await wait { address.claimed }
        // The other is kept until the claimed one says hello: it may yet be needed.
        #expect(!name.closed)
        #expect(!name.wrote)
        #expect(connection.state != .connected)
        address.hello(routeProbes: true)
        try await wait { connection.state == .connected }
        #expect(name.closed)
        // Only the winner is the connection: it alone sends.
        connection.retryNow()
        try await wait { !address.messages(of: "list_sessions").isEmpty }
        #expect(!name.wrote)
        try await Task.sleep(for: .milliseconds(150))
        #expect(test.sockets.count == 2)
    }

    @Test func aLateAnswerFromTheLoserIsClosedAndNeverClaimed() async throws {
        let test = try racing()
        defer { test.cleanUp() }
        let connection = test.connection
        connection.appResumed()
        try await wait { test.sockets.count == 2 }
        let (name, address) = (test.sockets[0], test.sockets[1])
        name.routeReady()
        try await wait { name.claimed }
        // Accepted too, but one claim at a time.
        address.routeReady()
        try await Task.sleep(for: .milliseconds(30))
        #expect(!address.claimed)
        name.hello(routeProbes: true)
        try await wait { connection.state == .connected }
        #expect(address.closed)
        #expect(!address.wrote)
    }

    @Test func aClaimedRouteWithoutHelloMakesWayForTheOtherAcceptedOne() async throws {
        let test = try racing()
        defer { test.cleanUp() }
        let connection = test.connection
        connection.routeHelloDeadline = .milliseconds(60)
        connection.appResumed()
        try await wait { test.sockets.count == 2 }
        let (name, address) = (test.sockets[0], test.sockets[1])
        // Accepted, then the network went: the claim gets no hello.
        name.routeReady()
        try await wait { name.claimed }
        address.routeReady()
        try await wait { name.closed }
        #expect(address.claimed)
        address.hello(routeProbes: true)
        try await wait { connection.state == .connected }
        #expect(connection.activeURL?.absoluteString == Self.address)
        // And the address goes first next time, not the route that stalled.
        address.fail()
        try await wait(timeout: .seconds(3)) { test.sockets.count == 3 }
        #expect(test.sockets[2].url?.absoluteString == Self.address)
    }

    @Test func aClaimThatCannotBeSentMakesWayAtOnce() async throws {
        let test = try racing()
        defer { test.cleanUp() }
        let connection = test.connection
        connection.routeHelloDeadline = .seconds(30)
        connection.appResumed()
        try await wait { test.sockets.count == 2 }
        let (name, address) = (test.sockets[0], test.sockets[1])
        // Accepted, but the claim doesn't leave: no waiting out the hello deadline.
        name.refusesWrites = true
        name.routeReady()
        try await wait { name.closed }
        address.routeReady()
        try await wait { address.claimed }
        address.hello(routeProbes: true)
        try await wait { connection.state == .connected }
        #expect(connection.activeURL?.absoluteString == Self.address)
    }

    @Test func aFailedRouteMakesRoomForTheNextAtOnce() async throws {
        let test = try racing(Self.threeRoutes, headStart: .seconds(30))
        defer { test.cleanUp() }
        let connection = test.connection
        connection.appResumed()
        try await wait { test.sockets.count == 1 }
        test.sockets[0].fail()
        // No head start to wait out: nothing else is in flight.
        try await wait { test.sockets.count == 2 }
        #expect(connection.state == .offline("Can't reach Test Mac"))
        try await Task.sleep(for: .milliseconds(50))
        #expect(test.sockets.count == 2)
        test.sockets[1].fail()
        try await wait { test.sockets.count == 3 }
        #expect(test.sockets[2].url?.absoluteString == Self.local)
        test.sockets[2].fail()
        // All three failed: the usual retry, in the same order.
        try await wait(timeout: .seconds(3)) { test.sockets.count == 4 }
        #expect(test.sockets[3].url?.host() == "test.invalid")
    }

    @Test func twoSilentRoutesMakeRoomForAThird() async throws {
        let test = try racing(Self.threeRoutes)
        defer { test.cleanUp() }
        let connection = test.connection
        connection.routeAnswerDeadline = .milliseconds(100)
        connection.appResumed()
        try await wait { test.sockets.count == 2 }
        // Both upgraded, neither says a word: the first gives way to the local network.
        try await wait { test.sockets.count == 3 }
        #expect(test.sockets[0].closed)
        #expect(!test.sockets[1].closed)
        let lan = test.sockets[2]
        #expect(lan.url?.absoluteString == Self.local)
        lan.routeReady()
        try await wait { lan.claimed }
        lan.hello(routeProbes: true)
        try await wait { connection.state == .connected }
        #expect(connection.route == .localNetwork)
        #expect(test.sockets[1].closed)
    }

    @Test func theLastRoutesAreKeptWhenNothingElseIsLeftToTry() async throws {
        let test = try racing()
        defer { test.cleanUp() }
        let connection = test.connection
        connection.routeAnswerDeadline = .milliseconds(30)
        connection.routeHelloDeadline = .milliseconds(30)
        connection.appResumed()
        try await wait { test.sockets.count == 2 }
        try await Task.sleep(for: .milliseconds(120))
        // Silent, but nothing untried: giving up would only mean starting over.
        #expect(!test.sockets[0].closed && !test.sockets[1].closed)
        test.sockets[1].fail()
        test.sockets[0].routeReady()
        try await wait { test.sockets[0].claimed }
        // A slow hello on the only route left is waited for, as before routes raced.
        try await Task.sleep(for: .milliseconds(120))
        #expect(!test.sockets[0].closed)
        test.sockets[0].hello(routeProbes: true)
        try await wait { connection.state == .connected }
    }

    @Test func aRevokedTokenOnEitherRouteStopsTheRace() async throws {
        let test = try racing()
        defer { test.cleanUp() }
        let connection = test.connection
        connection.appResumed()
        try await wait { test.sockets.count == 2 }
        let (name, address) = (test.sockets[0], test.sockets[1])
        address.fail(status: 401)
        try await wait { connection.state == .unauthorized }
        #expect(name.closed)
        // A late answer on the other route doesn't connect a revoked phone.
        name.routeReady()
        try await Task.sleep(for: .milliseconds(1300))
        #expect(connection.state == .unauthorized)
        #expect(test.sockets.count == 2)
        #expect(!name.claimed && !address.claimed)
    }

    @Test func aRevocationAfterTheOtherRouteWasAcceptedStillStops() async throws {
        let test = try racing()
        defer { test.cleanUp() }
        let connection = test.connection
        connection.appResumed()
        try await wait { test.sockets.count == 2 }
        let (name, address) = (test.sockets[0], test.sockets[1])
        // Accepted and claimed first; the 401 on the other route comes after.
        name.routeReady()
        try await wait { name.claimed }
        address.fail(status: 401)
        try await wait { connection.state == .unauthorized }
        #expect(name.closed)
        // The claimed one's hello, had it come, changes nothing.
        name.hello(routeProbes: true)
        try await Task.sleep(for: .milliseconds(1300))
        #expect(connection.state == .unauthorized)
        #expect(test.sockets.count == 2)
    }

    @Test func aRefusedClaimStopsTheRaceAsA401Does() async throws {
        let test = try racing()
        defer { test.cleanUp() }
        let connection = test.connection
        connection.appResumed()
        try await wait { test.sockets.count == 2 }
        let (name, address) = (test.sockets[0], test.sockets[1])
        name.routeReady()
        try await wait { name.claimed }
        // Revoked while the probe waited: the Mac says so and closes it.
        name.refuseRoute()
        try await wait { connection.state == .unauthorized }
        #expect(address.closed)
        try await Task.sleep(for: .milliseconds(1300))
        #expect(connection.state == .unauthorized)
        #expect(test.sockets.count == 2)
    }

    @Test func onlyHelloMakesARouteTheConnection() async throws {
        let test = try racing()
        defer { test.cleanUp() }
        let connection = test.connection
        connection.appResumed()
        try await wait { test.sockets.count == 2 }
        let (name, address) = (test.sockets[0], test.sockets[1])
        // A message this app doesn't know, and an error, on an unclaimed route.
        address.push(#"{"type":"something_new"}"#)
        address.push(#"{"type":"error","message":"busy"}"#)
        name.routeReady()
        try await wait { name.claimed }
        try await Task.sleep(for: .milliseconds(50))
        #expect(connection.state != .connected)
        #expect(!address.closed && !name.closed)
        name.hello(routeProbes: true)
        name.sessions([TestSocket.sessionRow("a")])
        try await wait { connection.sessions.map(\.id) == ["a"] }
        #expect(address.closed)
        #expect(connection.activeURL?.host() == "test.invalid")
    }

    @Test func aMacThatServesARouteWithoutAClaimIsTheConnection() async throws {
        let test = try racing()
        defer { test.cleanUp() }
        let connection = test.connection
        connection.appResumed()
        try await wait { test.sockets.count == 2 }
        let (name, address) = (test.sockets[0], test.sockets[1])
        // An older build again, since the last hello: hello at once.
        address.hello()
        try await wait { connection.state == .connected }
        #expect(name.closed)
        #expect(!address.claimed)
        // A frame on it after the hello is handled as the connection's.
        address.sessions([TestSocket.sessionRow("a")])
        try await wait { connection.sessions.map(\.id) == ["a"] }
    }

    @Test func aDraftLeavesOnceOnTheWinnerOnly() async throws {
        let test = try racing()
        defer { test.cleanUp() }
        let connection = test.connection
        connection.watch("a")
        connection.appResumed()
        try await wait { test.sockets.count == 2 }
        let first = test.sockets[0]
        first.routeReady()
        try await wait { first.claimed }
        first.hello(routeProbes: true, handoff: true)
        try await wait { test.sockets[1].closed }
        first.sessions([TestSocket.sessionRow("a", seq: 1)])
        try await wait { !first.messages(of: "subscribe").isEmpty }
        first.push(Self.replay("a", events: [Self.event("a", 1, "a1")]))
        first.subscribed("a", at: 1)
        let a = connection.timeline(for: "a")
        try await wait { a.isLive }
        // Wi-Fi goes: the ping fails, and the app starts looking for another route.
        connection.networkPathChanged()
        try #require(first.pings.count == 1)
        first.pings[0](false)
        try await wait { test.sockets.count == 4 }
        #expect(!first.closed && a.isLive)
        first.fail()
        try await wait { !a.isLive && test.sockets.count >= 3 }
        #expect(connection.sendPrompt(session: "a", text: "Written offline"))
        let offline = try #require(a.pending.last?.wireId)
        let (name, address) = (test.sockets[2], test.sockets[3])
        name.routeReady()
        try await wait { name.claimed }
        address.routeReady()
        name.hello(routeProbes: true)
        name.sessions([TestSocket.sessionRow("a", seq: 1)])
        try await wait { !name.messages(of: "subscribe").isEmpty }
        name.push(Self.replay("a", events: []))
        name.subscribed("a", at: 1)
        try await wait { a.isLive && !name.commands(of: "send_prompt").isEmpty }
        // Another snapshot doesn't send it again; the loser never sent a thing.
        name.sessions([TestSocket.sessionRow("a", seq: 1)])
        try await Task.sleep(for: .milliseconds(50))
        let sent = name.commands(of: "send_prompt")
        #expect(sent.count == 1)
        #expect(sent.first?["id"] as? String == offline)
        #expect(address.closed && !address.wrote)
    }

    @Test func aReplacementClaimKeepsTheOldRouteUsableUntilHello() async throws {
        let test = try racing(headStart: .seconds(30))
        defer { test.cleanUp() }
        let connection = test.connection
        connection.appResumed()
        try await wait { test.sockets.count == 1 }
        let first = test.sockets[0]
        first.routeReady()
        try await wait { first.claimed }
        first.hello(routeProbes: true, handoff: true)
        try await wait { connection.state == .connected }

        connection.networkPathChanged()
        let failedPing = try #require(first.pings.first)
        failedPing(false)
        try await wait { test.sockets.count == 2 }
        let second = test.sockets[1]
        #expect(second.probeHeader == "handoff")
        second.routeReady()
        try await wait { second.claimed }
        #expect(connection.state == .connected)
        #expect(!first.closed && second.messages(of: "list_sessions").isEmpty)
        connection.retryNow()
        #expect(first.messages(of: "list_sessions").count == 1)

        second.hello(routeProbes: true, handoff: true)
        try await wait { first.closed && !second.messages(of: "get_auto_fresh_default").isEmpty }
        #expect(second.messages(of: "confirm_route").count == 1)
        #expect(connection.state == .connected)
    }

    @Test func aSilentSocketGoesOfflineAndRetriesWhenEveryHandoffRouteFails() async throws {
        let test = try racing(headStart: .seconds(30))
        defer { test.cleanUp() }
        let connection = test.connection
        connection.heartbeatInterval = .seconds(60)
        connection.pingTimeout = .milliseconds(150)
        connection.troubleDelay = .milliseconds(20)
        connection.appResumed()
        try await wait { test.sockets.count == 1 }
        let first = test.sockets[0]
        first.routeReady()
        try await wait { first.claimed }
        first.hello(routeProbes: true, handoff: true)
        try await wait { connection.state == .connected }

        connection.networkPathChanged()
        try await wait { test.sockets.count == 2 }
        test.sockets[1].fail()
        try await wait { test.sockets.count == 3 }
        test.sockets[2].fail()
        #expect(connection.state == .connected && !first.closed)

        // The old socket never reports an error or answers a ping.
        try await wait { connection.state == .offline("Connection lost") && first.closed }
        #expect(first.pings.count == 3)
        try await wait { connection.troubled }
        try await wait { test.sockets.count == 4 }
        let retry = test.sockets[3]
        retry.routeReady()
        try await wait { retry.claimed }
        retry.hello(routeProbes: true, handoff: true)
        try await wait { connection.state == .connected && !connection.troubled }
    }

    @Test func aLatePongCancelsAnUngreetedReplacementAfterAPathChange() async throws {
        let test = try TestConnection()
        defer { test.cleanUp() }
        let connection = test.connection
        connection.pingTimeout = .milliseconds(50)
        connection.appResumed()
        try await wait { test.sockets.count == 1 }
        let first = test.sockets[0]
        first.hello()
        try await wait { connection.state == .connected }

        connection.networkPathChanged()
        let pong = try #require(first.pings.first)
        try await wait { test.sockets.count == 2 }
        pong(true)
        try await wait { test.sockets[1].closed }
        #expect(!first.closed && connection.state == .connected)
    }

    @Test func theLocalRouteIsPinnedBeforeItsSocketOpensAndPreferredOnceItWins() async throws {
        let test = try racing {
            $0.lanURLs = [URL(string: Self.local)!]
            $0.lanCert = Self.fingerprint
        }
        defer { test.cleanUp() }
        let connection = test.connection
        connection.appResumed()
        try await wait { test.sockets.count == 2 }
        let lan = test.sockets[1]
        #expect(lan.url?.absoluteString == Self.local)
        #expect(lan.pinnedWhenOpened == ["192.168.1.20"])
        #expect(lan.timeout == 4)
        lan.routeReady()
        try await wait { lan.claimed }
        lan.hello(routeProbes: true)
        try await wait { connection.state == .connected }
        #expect(connection.route == .localNetwork)
        #expect(test.sockets[0].closed)
        // Next time the local network goes first.
        lan.close()
        try await wait(timeout: .seconds(3)) { test.sockets.count == 3 }
        #expect(test.sockets[2].url?.absoluteString == Self.local)
        #expect(test.sockets[2].pinnedWhenOpened == ["192.168.1.20"])
    }

    @Test func duringARaceOnlyTheMacsCertificateIsTrustedOnTheLocalNetwork() async throws {
        let test = try racing {
            $0.lanURLs = [URL(string: Self.local)!]
            $0.lanCert = TestCertificate.macFingerprint
        }
        defer { test.cleanUp() }
        let connection = test.connection
        connection.appResumed()
        try await wait { test.sockets.count == 2 }
        // Both routes in flight; the TLS handshakes are decided by the pinner.
        let pinner = connection.lanPinner
        #expect(try TestCertificate.decision(pinner, host: "192.168.1.20", der: TestCertificate.mac) == .useCredential)
        // Another certificate on the Mac's address (someone else on the network) is refused.
        #expect(try TestCertificate.decision(pinner, host: "192.168.1.20", der: TestCertificate.other) == .cancelAuthenticationChallenge)
        // Hosts off the local route keep the system's checks.
        #expect(try TestCertificate.decision(pinner, host: "test.invalid", der: TestCertificate.other) == .performDefaultHandling)
    }

    @Test func stoppingDuringARaceClosesEverySocket() async throws {
        let test = try racing()
        defer { test.cleanUp() }
        let connection = test.connection
        connection.appResumed()
        try await wait { test.sockets.count == 2 }
        connection.disconnect()
        let allClosed = test.sockets.allSatisfy { $0.closed }
        #expect(allClosed)
        test.sockets[0].routeReady()
        try await Task.sleep(for: .milliseconds(100))
        #expect(connection.state == .offline("Disconnected"))
        #expect(!test.sockets[0].claimed)
        #expect(test.sockets.count == 2)
    }

    @Test func comingBackToTheAppStartsARaceInFlightOver() async throws {
        let test = try racing(headStart: .seconds(30))
        defer { test.cleanUp() }
        let connection = test.connection
        connection.appResumed()
        try await wait { test.sockets.count == 1 }
        connection.appEnteredBackground()
        connection.appResumed()
        try await wait { test.sockets.count == 2 }
        #expect(test.sockets[0].closed)
        #expect(test.sockets[1].url?.host() == "test.invalid")
        // A path change doesn't restart it.
        connection.networkPathChanged()
        try await Task.sleep(for: .milliseconds(50))
        #expect(test.sockets.count == 2)
    }

    @Test func onlyShortProbeFramesAreProbeAnswers() {
        #expect(DaemonConnection.isRouteReady(#"{"type":"route_ready"}"#))
        #expect(!DaemonConnection.isRouteReady(#"{"type":"hello","protocol":1}"#))
        #expect(!DaemonConnection.isRouteReady("route_ready"))
        #expect(DaemonConnection.routeProbeFrame(#"{"type":"route_refused"}"#) == "route_refused")
        #expect(DaemonConnection.routeProbeFrame(#"{"type":"error","message":"x"}"#) == nil)
        #expect(DaemonConnection.claimRouteFrame == #"{"type":"claim_route"}"#)
    }

    private static func event(_ session: String, _ seq: Int, _ text: String) -> String {
        #"{"session":"\#(session)","seq":\#(seq),"at_ms":\#(seq),"source":"hook","kind":{"type":"user_message","text":"\#(text)","origin":{"from":"terminal"}}}"#
    }

    private static func replay(_ session: String, events: [String]) -> String {
        #"{"type":"events","session":"\#(session)","events":[\#(events.joined(separator: ","))]}"#
    }
}

/// Two self-signed certificates (made for these tests), and what the pinner
/// decides when a TLS handshake presents one.
private enum TestCertificate {
    static let mac = Data(base64Encoded: "MIIBHTCBxAIJAI+xdpElpz7eMAoGCCqGSM49BAMCMBYxFDASBgNVBAMMC3N0eXItdGVzdC1hMCAXDTI2MTIyNjE1MDQ1NFoYDzIxMjYxMjAyMTUwNDU0WjAWMRQwEgYDVQQDDAtzdHlyLXRlc3QtYTBZMBMGByqGSM49AgEGCCqGSM49AwEHA0IABCLpR+1UOPz8Y24dEHOTGn6dZ7VKx/l+exOdwB7B1kP9E8+/IIjOJvLIpxrnbNI6PFkk4JwPEaAi9t07tRr5V9AwCgYIKoZIzj0EAwIDSAAwRQIgRD45ENApy3w5tSWn6LNlB9Qj5UyIjX1R0EAVAxeFjbQCIQC3A+J4cnycjO/hn+I2OKVpz10cfQlv8nP2jX6olakIVQ==")!
    static let macFingerprint = "f09962e5180f62bd13421905b7616e1da8e8b8192eef5b61d636e76fa953beea"
    static let other = Data(base64Encoded: "MIIBHTCBxAIJALAOkr0qWlUdMAoGCCqGSM49BAMCMBYxFDASBgNVBAMMC3N0eXItdGVzdC1iMCAXDTI2MTIyNjE1MDQ1NFoYDzIxMjYxMjAyMTUwNDU0WjAWMRQwEgYDVQQDDAtzdHlyLXRlc3QtYjBZMBMGByqGSM49AgEGCCqGSM49AwEHA0IABAaQj7ulbZGgruziGGSaDQ03miU8xVWmZlHdwneuE+OuOq/R30kCDGCNUgPMYwGW1ndCV+VMvkdhq4wTnVTeZx0wCgYIKoZIzj0EAwIDSAAwRQIhAMtNj2nMX++2YCfPYtMqd7dDKWGDJbawo3Br2TvxAoCiAiBR9qRWHxkmZAs2yVS88yjY/XEAVNM9bWCj77JMfjhRSg==")!

    private final class Space: URLProtectionSpace {
        let trust: SecTrust
        init(host: String, trust: SecTrust) {
            self.trust = trust
            super.init(host: host, port: 4720, protocol: NSURLProtectionSpaceHTTPS, realm: nil,
                       authenticationMethod: NSURLAuthenticationMethodServerTrust)
        }
        required init?(coder: NSCoder) { nil }
        override var serverTrust: SecTrust? { trust }
    }

    private final class Sender: NSObject, URLAuthenticationChallengeSender {
        func use(_ credential: URLCredential, for challenge: URLAuthenticationChallenge) {}
        func continueWithoutCredential(for challenge: URLAuthenticationChallenge) {}
        func cancel(_ challenge: URLAuthenticationChallenge) {}
    }

    static func decision(_ pinner: LanPinner, host: String, der: Data) throws -> URLSession.AuthChallengeDisposition {
        let certificate = try #require(SecCertificateCreateWithData(nil, der as CFData))
        var trust: SecTrust?
        SecTrustCreateWithCertificates(certificate, SecPolicyCreateSSL(true, host as CFString), &trust)
        let challenge = URLAuthenticationChallenge(
            protectionSpace: Space(host: host, trust: try #require(trust)), proposedCredential: nil,
            previousFailureCount: 0, failureResponse: nil, error: nil, sender: Sender())
        var disposition: URLSession.AuthChallengeDisposition?
        pinner.urlSession(URLSession.shared, didReceive: challenge) { d, _ in disposition = d }
        return try #require(disposition)
    }
}

@MainActor
private final class TestConnection {
    let credentials: Credentials
    let defaults: UserDefaults
    let cache: SessionEventCache
    private let suite = "DaemonReconnectTests.\(UUID().uuidString)"
    private(set) var sockets: [TestSocket] = []
    lazy var connection: DaemonConnection = DaemonConnection(credentials: credentials, outboxDefaults: defaults,
                                           eventCache: cache, makeSocket: { [unowned self] request in
        let socket = TestSocket()
        socket.url = request.url
        socket.enrichmentHeader = request.value(forHTTPHeaderField: "Styr-Session-Enrichment")
        socket.probeHeader = request.value(forHTTPHeaderField: "Styr-Route-Probe")
        socket.timeout = request.timeoutInterval
        socket.pinnedWhenOpened = connection.pinnedLanHosts
        sockets.append(socket)
        return socket
    })

    init(cacheLimit: Int = 0, routes: (inout Credentials) -> Void = { _ in }) throws {
        defaults = try #require(UserDefaults(suiteName: suite))
        var credentials = Credentials(wsURL: try #require(URL(string: "ws://test.invalid/v1/ws")),
                                      token: "test", deviceId: suite, host: "Test Mac")
        routes(&credentials)
        self.credentials = credentials
        let root = FileManager.default.temporaryDirectory.appending(path: suite)
        cache = SessionEventCache(root: root, sessionLimit: cacheLimit)
    }

    func cleanUp() {
        connection.disconnect()
        defaults.removePersistentDomain(forName: suite)
    }
}

@MainActor
private final class TestSocket: DaemonSocket {
    var statusCode: Int?
    var url: URL?
    var enrichmentHeader: String?
    var probeHeader: String?
    var timeout: TimeInterval?
    var pinnedWhenOpened: Set<String> = []
    /// Writes don't leave (a network that just went).
    var refusesWrites = false
    private(set) var closed = false
    private(set) var pings: [@Sendable (Bool) -> Void] = []
    private var writes: [[String: Any]] = []
    private var incoming: [String] = []
    private var reader: CheckedContinuation<String?, any Error>?

    func resume() {}

    func close() {
        closed = true
        reader?.resume(throwing: CancellationError())
        reader = nil
    }

    func receiveText() async throws -> String? {
        if closed { throw CancellationError() }
        if !incoming.isEmpty { return incoming.removeFirst() }
        return try await withCheckedThrowingContinuation { reader = $0 }
    }

    func write(_ text: String, completion: @escaping @Sendable (Bool) -> Void) {
        guard !refusesWrites else { return completion(false) }
        if let message = try? JSONSerialization.jsonObject(with: Data(text.utf8)) as? [String: Any] {
            writes.append(message)
        }
        completion(!closed)
    }

    func ping(completion: @escaping @Sendable (Bool) -> Void) {
        pings.append(completion)
    }

    func messages(of type: String) -> [[String: Any]] {
        writes.filter { $0["type"] as? String == type }
    }

    func commands(of type: String) -> [[String: Any]] {
        messages(of: "command").compactMap { $0["command"] as? [String: Any] }
            .filter { $0["type"] as? String == type }
    }

    var interruptedSessions: [String] {
        messages(of: "command").compactMap { frame in
            guard let command = frame["command"] as? [String: Any], command["type"] as? String == "interrupt"
            else { return nil }
            return frame["session"] as? String
        }
    }

    func push(_ frame: String) {
        if let reader {
            self.reader = nil
            reader.resume(returning: frame)
        } else {
            incoming.append(frame)
        }
    }

    func hello(historyWindows: Bool = false, catchUpSinceMs: Int64? = nil,
               routeProbes: Bool = false, handoff: Bool = false) {
        let capability = historyWindows ? #","history_windows_supported":true"# : ""
        let gap = catchUpSinceMs.map { #","catch_up_since_ms":\#($0)"# } ?? ""
        let probes = routeProbes ? #","route_probes_supported":true"# : ""
        let routeHandoff = handoff ? #","route_handoff_supported":true"# : ""
        push(#"{"type":"hello","protocol":1,"daemon_version":"test","device_id":"test","host":"Test Mac"\#(capability)\#(gap)\#(probes)\#(routeHandoff)}"#)
    }

    /// A Mac that knows route probes: the token was accepted on this route.
    func routeReady() {
        push(#"{"type":"route_ready"}"#)
    }

    /// The Mac refused the claim (the device was revoked while the probe waited), then closed it.
    func refuseRoute() {
        push(#"{"type":"route_refused"}"#)
    }

    /// The socket ends, as a refused or dead route does (`status` 401: revoked).
    func fail(status: Int? = nil) {
        statusCode = status
        close()
    }

    var claimed: Bool { !messages(of: "claim_route").isEmpty }
    var wrote: Bool { !writes.isEmpty }

    func sessions(a: Int, b: Int) {
        sessions([Self.sessionRow("a", seq: a), Self.sessionRow("b", seq: b)])
    }

    static func sessionRow(_ id: String, seq: Int = 0, updatedMs: Int = 0) -> String {
        #"{"id":"\#(id)","agent":"codex","native_id":"\#(id)","shared":true,"status":"waiting","created_ms":0,"updated_ms":\#(updatedMs),"last_seq":\#(seq)}"#
    }

    func updateSession(_ id: String, updatedMs: Int = 0) {
        push(#"{"type":"session_updated","session":\#(Self.sessionRow(id, updatedMs: updatedMs))}"#)
    }

    func sessions(_ rows: [String], core: Bool = false) {
        let type = core ? "sessions_core" : "sessions"
        push(#"{"type":"\#(type)","sessions":[\#(rows.joined(separator: ","))]}"#)
    }

    func subscribed(_ session: String, at seq: Int) {
        push(#"{"type":"subscribed","session":"\#(session)","last_seq":\#(seq)}"#)
    }
}
