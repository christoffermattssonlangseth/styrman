// The watch's state and its only way out: messages to the paired iPhone, which asks
// the Mac (see `WatchRelay` on the phone). Nothing here talks to a Mac.

import Foundation
import Observation
import WatchConnectivity
import WidgetKit

@MainActor
@Observable
final class WatchStore {
    static let shared = WatchStore()

    /// The latest list; from disk (old) until the phone answers.
    private(set) var payload: WatchPayload? = WatchCount.load()
    /// The list came from the phone since launch.
    private(set) var fresh = false
    private(set) var reachable = false
    private(set) var loading = false
    private(set) var problem: String?
    /// Allow / Deny tapped on a notification, to send and show the outcome of.
    var notificationAnswer: NotificationAnswer?

    struct NotificationAnswer: Identifiable, Equatable {
        let id = UUID()
        let machine: String
        let session: String
        let request: String
        let option: String
        let allow: Bool
        let title: String
    }

    @ObservationIgnored private let link = Link()

    func start() {
        guard WCSession.isSupported() else { return }
        link.store = self
        WCSession.default.delegate = link
        WCSession.default.activate()
    }

    func refresh() async {
        guard !loading else { return }
        loading = true
        defer { loading = false }
        let reply = await ask(.refresh)
        if case .failed(let message) = reply.outcome { problem = message }
    }

    /// Ask the phone; keeps the list it sends back.
    func ask(_ request: WatchRequest) async -> WatchReply {
        reachable = WCSession.default.isReachable
        let reply = await Self.send(request)
        if let payload = reply.payload { take(payload) }
        if case .failed = reply.outcome {} else { problem = nil }
        return reply
    }

    fileprivate func take(_ payload: WatchPayload) {
        self.payload = payload
        fresh = true
        problem = nil
        WatchCount.save(payload)
        WidgetCenter.shared.reloadTimelines(ofKind: WatchCount.widgetKind)
    }

    fileprivate func reachabilityChanged(_ now: Bool) {
        let was = reachable
        reachable = now
        if now && !was { Task { await refresh() } }
    }

    /// Off the main actor: WatchConnectivity calls back on its own queue.
    private nonisolated static func send(_ request: WatchRequest) async -> WatchReply {
        let session = WCSession.default
        guard session.activationState == .activated, session.isReachable else {
            // Ask again once the phone is back; the list then comes as context.
            if session.activationState == .activated, request == .refresh {
                session.transferUserInfo([WatchWire.key: "refresh"])
            }
            return WatchReply(outcome: .failed("Can't reach your iPhone. Keep it nearby with Bluetooth on."))
        }
        let data = WatchWire.encode(request)
        return await withCheckedContinuation { (done: CheckedContinuation<WatchReply, Never>) in
            session.sendMessageData(data, replyHandler: { reply in
                done.resume(returning: WatchWire.decode(WatchReply.self, reply)
                    ?? WatchReply(outcome: .failed("Update Styrman on your iPhone.")))
            }, errorHandler: { error in
                done.resume(returning: WatchReply(outcome: .failed("Your iPhone didn't answer. \(error.localizedDescription)")))
            })
        }
    }

    /// The WatchConnectivity delegate (its callbacks come on a background queue).
    private final class Link: NSObject, WCSessionDelegate, @unchecked Sendable {
        @MainActor weak var store: WatchStore?

        func session(_ session: WCSession, activationDidCompleteWith activationState: WCSessionActivationState,
                     error: (any Error)?) {
            let reachable = session.isReachable
            let context = session.receivedApplicationContext[WatchWire.key] as? Data
            Task { @MainActor in
                if let context, let payload = WatchWire.decode(WatchPayload.self, context), self.store?.fresh != true {
                    self.store?.take(payload)
                }
                self.store?.reachabilityChanged(reachable)
            }
        }

        func sessionReachabilityDidChange(_ session: WCSession) {
            let reachable = session.isReachable
            Task { @MainActor in self.store?.reachabilityChanged(reachable) }
        }

        func session(_ session: WCSession, didReceiveApplicationContext applicationContext: [String: Any]) {
            guard let data = applicationContext[WatchWire.key] as? Data,
                  let payload = WatchWire.decode(WatchPayload.self, data) else { return }
            Task { @MainActor in self.store?.take(payload) }
        }
    }
}
