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

    /// The latest list from the phone. Only kept in memory: what an agent asked stays
    /// off the watch's disk (the complication keeps just the count).
    private(set) var payload: WatchPayload?
    /// The list came from the phone since launch.
    private(set) var fresh = false
    private(set) var reachable = false
    private(set) var loading = false
    private(set) var problem: String?
    /// Allow / Deny tapped on a notification, to send and show the outcome of.
    var notificationAnswer: NotificationAnswer?
    /// Lists the phone began before this (its clock) are older than a write since.
    @ObservationIgnored private var floorMs: Int64 = 0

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
        if let at = reply.atMs { floorMs = max(floorMs, at) }
        if let payload = reply.payload {
            take(payload)
        } else if case .answer(let machine, let session, let id, _, _) = request, reply.outcome.answeredOrClosed {
            // The Macs were slow to list: at least drop the one just answered.
            drop(machine: machine, session: session, request: id)
        }
        switch reply.outcome {
        case .failed, .unknown: break
        default: problem = nil
        }
        return reply
    }

    /// A list begun before the one shown, or before a write since, is out of date.
    fileprivate func take(_ payload: WatchPayload) {
        guard payload.atMs >= floorMs, payload.atMs >= (self.payload?.atMs ?? 0) else { return }
        self.payload = payload
        fresh = true
        problem = nil
        WatchCount.save(payload)
        WidgetCenter.shared.reloadTimelines(ofKind: WatchCount.widgetKind)
    }

    private func drop(machine: String, session: String, request: String) {
        guard var now = payload else { return }
        now.items.removeAll { ($0.machine == machine || machine.isEmpty) && $0.session == session && $0.request == request }
        payload = now
        WatchCount.save(now)
        WidgetCenter.shared.reloadTimelines(ofKind: WatchCount.widgetKind)
    }

    fileprivate func reachabilityChanged(_ now: Bool) {
        let was = reachable
        reachable = now
        if now && !was { Task { await refresh() } }
    }

    /// Off the main actor: WatchConnectivity calls back on its own queue.
    nonisolated static func send(_ request: WatchRequest) async -> WatchReply {
        let session = WCSession.default
        guard session.activationState == .activated, session.isReachable else {
            // Ask again once the phone is back (once, however often asked); the list then comes as context.
            if session.activationState == .activated, request == .refresh,
               !session.outstandingUserInfoTransfers.contains(where: { $0.userInfo[WatchWire.key] as? String == "refresh" }) {
                session.transferUserInfo([WatchWire.key: "refresh"])
            }
            return WatchReply(outcome: .failed("Can't reach your iPhone. Keep it nearby with Bluetooth on."))
        }
        let data = WatchWire.encode(request)
        // Once a write is on its way, a lost reply doesn't mean it wasn't sent.
        let lost: WatchReply.Outcome = request.writes ? .unknown : .failed("Your iPhone didn't answer.")
        return await withCheckedContinuation { (done: CheckedContinuation<WatchReply, Never>) in
            session.sendMessageData(data, replyHandler: { reply in
                done.resume(returning: WatchWire.decode(WatchReply.self, reply)
                    ?? WatchReply(outcome: request.writes ? .unknown : .failed("Update Styrman on your iPhone.")))
            }, errorHandler: { _ in
                done.resume(returning: WatchReply(outcome: lost))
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
                if let context, let payload = WatchWire.decode(WatchPayload.self, context) {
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
