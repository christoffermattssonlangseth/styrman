// The machines this phone is paired with (your Mac, a remote one…): one connection
// each, and the one the app shows. Only the shown one stays connected; the others
// push their notifications, and tapping one shows its machine.

import Foundation
import Observation

@MainActor
@Observable
final class Machines {
    /// Paired machines, in the order they were paired.
    private(set) var all: [DaemonConnection]
    /// The machine shown: one of `all`, or a connection about to be paired when
    /// there are none.
    private(set) var current: DaemonConnection
    /// "Add a machine" is open (the pairing screen, in a sheet).
    var adding = false
    /// Whether the app is in front (only then is the shown machine connected).
    @ObservationIgnored var active = false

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

    /// Show another machine.
    func select(_ c: DaemonConnection) {
        guard c !== current, all.contains(where: { $0 === c }) else { return }
        current.disconnect()
        current = c
        if let id = c.credentials?.deviceId { try? CredentialStore.change { $0.current = id } }
        if active { c.connect() }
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

    /// A connection was just paired (by the first-run screen, a link, or "Add a
    /// machine"): it joins, replacing an earlier pairing with the same Mac, and is shown.
    func adopt(_ c: DaemonConnection) {
        guard let creds = c.credentials else { return }
        let replaced = all.filter { $0 !== c && ($0.credentials?.deviceId == creds.deviceId || $0.credentials?.wsURL == creds.wsURL) }
        replaced.forEach { $0.disconnect() }
        all.removeAll { r in replaced.contains { $0 === r } }
        if !all.contains(where: { $0 === c }) { all.append(c) }
        c.pushToken = pushToken
        if current !== c {
            current.disconnect()
            current = c
        }
        adding = false
    }

    /// A machine was forgotten: show another (or pairing, with none left).
    func drop(_ c: DaemonConnection) {
        all.removeAll { $0 === c }
        guard current === c else { return }
        if let next = all.first {
            current = next
            if let id = next.credentials?.deviceId { try? CredentialStore.change { $0.current = id } }
            if active { next.connect() }
        } else {
            current = blank()
        }
    }

    /// Open a session (from a notification, a link…): on its machine when known,
    /// else the one that has it.
    func open(session: String, machine: String? = nil) {
        if let machine, let c = all.first(where: { $0.credentials?.deviceId == machine }) {
            select(c)
            c.requestedSession = session
            return
        }
        // The shown machine has it, or there's no other to look on.
        if all.count <= 1 || current.session(session) != nil {
            current.requestedSession = session
            return
        }
        Task {
            let found = await CredentialStore.machine(for: session)
            let c = all.first { $0.credentials?.deviceId == found?.deviceId } ?? current
            select(c)
            c.requestedSession = session
        }
    }

    /// The app came to the front, or went away.
    func setActive(_ on: Bool) {
        active = on
        if on { current.connect() } else { current.disconnect() }
    }
}
