import Foundation
import Testing
@testable import Styrman

@MainActor
struct BackgroundGraceTests {
    @MainActor final class Env {
        var time = Date(timeIntervalSince1970: 1000)
        var began = 0, ended: [Int] = [], disconnects = 0, reconnects = 0
        var expire: (@MainActor () -> Void)?
        lazy var grace = BackgroundGrace(
            grace: 25,
            now: { [unowned self] in time },
            sleep: { _ in try await Task.sleep(for: .seconds(3600)) }, // cancelled or released by hand
            beginTask: { [unowned self] e in began += 1; expire = e; return 7 },
            endTask: { [unowned self] id in ended.append(id) },
            disconnect: { [unowned self] in disconnects += 1 },
            reconnect: { [unowned self] in reconnects += 1 })
    }

    private func fixtureConnection() -> DaemonConnection {
        DaemonConnection(fixtureCredentials: Credentials(
            wsURL: URL(string: "ws://h:4719/v1/ws")!, token: "t", deviceId: "d", host: "h"))
    }

    @Test func quickSwitchKeepsTheConnection() {
        let e = Env()
        e.grace.enteredBackground()
        #expect(e.began == 1 && e.grace.holding && e.disconnects == 0)
        e.time += 5
        e.grace.becameActive()
        #expect(e.disconnects == 0)
        #expect(e.ended == [7])
        #expect(!e.grace.holding)
    }

    @Test func graceEndDisconnectsOnceThenResumeReconnects() {
        let e = Env()
        e.grace.enteredBackground()
        e.grace.release()
        e.grace.release()
        #expect(e.disconnects == 1 && e.ended == [7])
        e.time += 60
        e.grace.becameActive()
        #expect(e.disconnects == 1)
        #expect(e.reconnects == 1)
    }

    @Test func expirationHandlerDisconnects() {
        let e = Env()
        e.grace.enteredBackground()
        e.expire?()
        #expect(e.disconnects == 1 && e.ended == [7])
    }

    @Test func suspendedPastTheGraceLetsGoBeforeReconnecting() {
        let e = Env()
        e.grace.enteredBackground()
        e.time += 120 // suspended: the timer never ran
        e.grace.becameActive()
        #expect(e.disconnects == 1 && e.reconnects == 1)
    }

    @Test func secondBackgroundWhileHoldingIsIgnored() {
        let e = Env()
        e.grace.enteredBackground()
        e.grace.enteredBackground()
        #expect(e.began == 1)
    }

    @Test func quickReconnectNeverShowsTheBanner() async throws {
        let c = fixtureConnection()
        c.troubleDelay = .milliseconds(200)
        c.applyFixture(state: .offline("Disconnected"))
        c.appResumed()
        c.applyFixture(state: .connecting)
        try await Task.sleep(for: .milliseconds(80))
        #expect(!c.troubled)
        c.applyFixture(state: .connected)
        try await Task.sleep(for: .milliseconds(300))
        #expect(!c.troubled)
    }

    @Test func slowReconnectShowsItAfterTheDelay() async throws {
        let c = fixtureConnection()
        c.troubleDelay = .milliseconds(100)
        c.applyFixture(state: .connecting)
        #expect(!c.troubled)
        try await Task.sleep(for: .milliseconds(400))
        #expect(c.troubled)
    }

    @Test func troubleFromBeforeTheTripIsForgottenOnResume() async throws {
        let c = fixtureConnection()
        c.troubleDelay = .milliseconds(50)
        c.applyFixture(state: .connecting)
        try await Task.sleep(for: .milliseconds(300))
        #expect(c.troubled)
        c.appResumed()
        #expect(!c.troubled)
    }
}
