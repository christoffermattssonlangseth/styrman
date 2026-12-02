// The machines this phone is paired with (your Mac, a remote one…): one connection
// each, all of them live while the app is open. The list shows every machine's
// sessions together, and each session talks to its own machine.

import Foundation
import Observation

@MainActor
@Observable
final class Machines {
    /// Paired machines, in the order they were paired.
    private(set) var all: [DaemonConnection]
    /// The machine things without one of their own go to (new sessions start here
    /// first, usage, the Live Activity): the last one chosen. Before any pairing, a
    /// connection about to be paired.
    private(set) var current: DaemonConnection
    /// "Add a machine" is open (the pairing screen, in a sheet).
    var adding = false
    /// A session to open on top of everything (a notification, a link, one just started).
    var requestedSession: String?
    /// A session to open on top of the one shown (a helper's chat).
    var pushedSession: String?
    /// Whether the app is in front (only then are the machines connected).
    @ObservationIgnored private var active = false
    /// Sessions whose machine is known before its list arrives (opened from a
    /// notification as the app starts).
    @ObservationIgnored private var owners: [String: DaemonConnection] = [:]

    /// APNs token (hex): every machine gets it, so each can notify.
    @ObservationIgnored var pushToken: String? {
        didSet { all.forEach { $0.pushToken = pushToken } }
    }

    init() {
        let paired = CredentialStore.loadAll()
        let all = paired.machines.map { DaemonConnection(credentials: $0) }
        self.all = all
        current = all.first { $0.credentials?.deviceId == paired.current } ?? all.first ?? DaemonConnection(credentials: nil)
        for c in all { c.machines = self }
        current.machines = self
    }

    var paired: Bool { current.credentials != nil }
    /// More than one machine: sessions say which they're on.
    var several: Bool { all.count > 1 }

    /// Every machine's sessions.
    var sessions: [SessionSummary] { all.flatMap(\.sessions) }

    /// The machine a session is on.
    func connection(for session: String) -> DaemonConnection {
        if let c = owners[session] { return c }
        return all.first { $0.session(session) != nil } ?? all.first { $0.knows(session) } ?? current
    }

    /// Its name, when there's more than one to tell apart.
    func machineName(of session: String) -> String? {
        several ? connection(for: session).host : nil
    }

    /// The machine new things go to by default.
    func select(_ c: DaemonConnection) {
        guard c !== current, all.contains(where: { $0 === c }) else { return }
        current = c
        if let id = c.credentials?.deviceId { try? CredentialStore.change { $0.current = id } }
    }

    /// Pair with a machine: the first, or one more (a Mac already paired is paired
    /// again, in place of the old pairing).
    func pair(with link: PairingLink, deviceName: String) async throws {
        let c = paired ? blank() : current
        try await c.pair(with: link, deviceName: deviceName)
    }

    private func blank() -> DaemonConnection {
        let c = DaemonConnection(credentials: nil)
        c.machines = self
        c.pushToken = pushToken
        return c
    }

    /// A connection was just paired: it joins, replacing an earlier pairing with
    /// the same Mac.
    func adopt(_ c: DaemonConnection) {
        guard let creds = c.credentials else { return }
        let replaced = all.filter { $0 !== c && ($0.credentials?.deviceId == creds.deviceId || $0.credentials?.wsURL == creds.wsURL) }
        replaced.forEach { $0.disconnect() }
        owners = owners.filter { o in !replaced.contains { $0 === o.value } }
        all.removeAll { r in replaced.contains { $0 === r } }
        if !all.contains(where: { $0 === c }) { all.append(c) }
        c.pushToken = pushToken
        if current.credentials == nil || replaced.contains(where: { $0 === current }) { current = c }
        adding = false
    }

    /// A machine was forgotten.
    func drop(_ c: DaemonConnection) {
        all.removeAll { $0 === c }
        owners = owners.filter { $0.value !== c }
        guard current === c else { return }
        if let next = all.first {
            current = next
            if let id = next.credentials?.deviceId { try? CredentialStore.change { $0.current = id } }
        } else {
            current = blank()
        }
    }

    /// Open a session (from a notification, a link…) on its machine: the one named,
    /// the one that has it, or (asked) the one that knows it.
    func open(session: String, machine: String? = nil) {
        if let machine, let c = all.first(where: { $0.credentials?.deviceId == machine }) {
            return request(session, on: c)
        }
        if !several || all.contains(where: { $0.knows(session) }) {
            requestedSession = session
            return
        }
        Task {
            let found = await CredentialStore.machine(for: session)
            if let c = all.first(where: { $0.credentials?.deviceId == found?.deviceId }) { owners[session] = c }
            requestedSession = session
        }
    }

    func request(_ session: String, on c: DaemonConnection) {
        owners[session] = c
        requestedSession = session
    }

    func push(_ session: String, on c: DaemonConnection) {
        owners[session] = c
        pushedSession = session
    }

    /// The app came to the front, or went away: every machine connects, or lets go
    /// (each then notifies instead).
    func setActive(_ on: Bool) {
        active = on
        for c in all { if on { c.connect() } else { c.disconnect() } }
    }

    func retryAll() { all.forEach { $0.retryNow() } }

    /// Fetch these sessions' conversations ahead, each from its machine.
    func preload(_ ids: [String]) {
        for c in all {
            let mine = ids.filter { c.session($0) != nil }
            c.preload(mine)
        }
    }
}
