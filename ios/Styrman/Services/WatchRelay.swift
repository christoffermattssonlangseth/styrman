// The Apple Watch's way to the Macs: the watch asks this phone over WatchConnectivity
// and the phone asks the Mac with the safe screen's client (`SafeBackend`), which
// needs neither the app's live connection nor the app on screen, so it works with
// the phone locked in a bag. An answer goes only to the very request the watch
// showed, after checking with the Mac that it is still open.

import Foundation

struct WatchRelayCore: Sendable {
    var backend: SafeBackend
    var now: @Sendable () -> Date = { .now }
    /// How long a write waits for the fresh list before answering without it.
    var listAfterWrite: Double = 4

    static let maxItems = 20
    static let lineChars = 120
    /// What the approval screen shows, details included; longer requests can only be denied there.
    static let textChars = 1_200
    static let replyChars = 500

    private static func clip(_ text: String, _ max: Int) -> (String, Bool) {
        let flat = text.trimmingCharacters(in: .whitespacesAndNewlines)
        guard flat.count > max else { return (flat, false) }
        return (String(flat.prefix(max - 1)) + "…", true)
    }

    private static func oneLine(_ text: String) -> String {
        let first = text.split(whereSeparator: \.isNewline).first.map(String.init) ?? text
        return clip(first, lineChars).0
    }

    private static func rank(_ kind: WatchItem.Kind) -> Int {
        switch kind {
        case .approval, .question: 0
        case .error: 1
        case .yourTurn: 2
        }
    }

    /// What needs you on one Mac, in the Mac's order (those asking first).
    static func items(on machine: String, _ snapshot: SafeSnapshot) -> [WatchItem] {
        var out: [WatchItem] = []
        for s in snapshot.sessions {
            func item(_ kind: WatchItem.Kind, line: String, request: String? = nil, text: String? = nil,
                      allow: WatchItem.Option? = nil, deny: WatchItem.Option? = nil) -> WatchItem {
                WatchItem(kind: kind, machine: machine, session: s.id, agent: s.agent, repo: s.repo, name: s.name,
                          line: line, request: request, text: text, allow: allow, deny: deny,
                          acceptsPrompts: s.acceptsPrompts)
            }
            for r in s.requests {
                if r.id.hasPrefix("unreadable-") || r.questions?.isEmpty == false {
                    let question = r.questions?.first?.question ?? r.text
                    out.append(item(.question, line: oneLine(question), request: r.id,
                                    text: clip(question, textChars).0))
                    continue
                }
                // The tool's input too: a short title can hide what an edit changes.
                let detail = r.detail.map { $0.trimmingCharacters(in: .whitespacesAndNewlines) } ?? ""
                let full = detail.isEmpty || detail == r.text ? r.text : r.text + "\n\n" + detail
                let (text, cut) = clip(full, textChars)
                // As on the safe screen: nothing is allowed that can't be read in full.
                let whole = !cut && r.truncated != true
                let allow = whole
                    ? (r.options.first { $0.kind == "allow_once" }.map { WatchItem.Option(id: $0.id, label: "Allow") }
                        ?? r.options.first { $0.kind == "allow_always" }.map { WatchItem.Option(id: $0.id, label: "Allow always") })
                    : nil
                let deny = (r.options.first { $0.kind == "reject_once" } ?? r.options.first { $0.kind == "reject_always" })
                    .map { WatchItem.Option(id: $0.id, label: "Deny") }
                let hasAllow = r.options.contains { $0.allows }
                if deny == nil && !hasAllow {
                    out.append(item(.question, line: oneLine(r.text), request: r.id, text: text))
                } else {
                    out.append(item(.approval, line: oneLine(r.text), request: r.id, text: text, allow: allow, deny: deny))
                }
            }
            guard s.requests.isEmpty else { continue }
            switch s.status {
            case "needs_approval": out.append(item(.question, line: "Needs you"))
            case "waiting": out.append(item(.yourTurn, line: "Your turn"))
            case "error": out.append(item(.error, line: "Stopped with an error"))
            default: break
            }
        }
        return out
    }

    static func payload(_ results: [(Credentials, Result<SafeSnapshot, any Error>)], at date: Date) -> WatchPayload {
        var all: [WatchItem] = []
        var unreachable: [String] = []
        for (c, result) in results {
            switch result {
            case .success(let snapshot): all += items(on: c.deviceId, snapshot)
            // No stale approvals: what can't be reached isn't offered.
            case .failure: unreachable.append(c.host)
            }
        }
        let ordered = all.enumerated()
            .sorted { (rank($0.element.kind), $0.offset) < (rank($1.element.kind), $1.offset) }
            .map(\.element)
        return WatchPayload(items: Array(ordered.prefix(maxItems)), more: max(0, ordered.count - maxItems),
                            unreachable: unreachable, unpaired: results.isEmpty,
                            atMs: Int64(date.timeIntervalSince1970 * 1000))
    }

    /// Every Mac at once, in pairing order; stamped with when it began.
    func payload() async -> WatchPayload {
        let started = now()
        let machines = backend.machines()
        let backend = backend
        let found = await withTaskGroup(of: (Int, Result<SafeSnapshot, any Error>).self) { group in
            for (i, c) in machines.enumerated() {
                group.addTask {
                    do { return (i, .success(try await backend.snapshot(c))) } catch { return (i, .failure(error)) }
                }
            }
            var out: [Int: Result<SafeSnapshot, any Error>] = [:]
            for await (i, r) in group { out[i] = r }
            return out
        }
        let results = machines.indices.compactMap { i in found[i].map { (machines[i], $0) } }
        return Self.payload(results, at: started)
    }

    /// `work`, or nil when it takes longer than `seconds`.
    static func within<T: Sendable>(_ seconds: Double, _ work: @escaping @Sendable () async -> T) async -> T? {
        await withTaskGroup(of: T?.self) { group in
            group.addTask { await work() }
            group.addTask {
                try? await Task.sleep(nanoseconds: UInt64(seconds * 1_000_000_000))
                return nil
            }
            let first = await group.next() ?? nil
            group.cancelAll()
            return first
        }
    }

    /// After a write: its outcome comes back even when a Mac is slow to list.
    private func written(_ outcome: WatchReply.Outcome) async -> WatchReply {
        let done = Int64(now().timeIntervalSince1970 * 1000)
        let core = self
        let list = await Self.within(listAfterWrite) { await core.payload() }
        return WatchReply(outcome: outcome, payload: list, atMs: done)
    }

    /// Where request `id` of `session` stands on one Mac.
    enum Lookup: Equatable {
        case open(WatchItem)
        /// There, but not something to answer from the watch.
        case onPhone
        case closed
        /// The session isn't on this Mac.
        case elsewhere
        /// The Mac's list is cut short or unreadable here: it can't say.
        case unsure
    }

    static func lookup(_ session: String, _ id: String, on machine: String, _ snapshot: SafeSnapshot) -> Lookup {
        if let item = items(on: machine, snapshot).first(where: { $0.session == session && $0.request == id }) {
            return item.kind == .approval ? .open(item) : .onPhone
        }
        guard let s = snapshot.sessions.first(where: { $0.id == session }) else {
            return (snapshot.omitted ?? 0) > 0 ? .unsure : .elsewhere
        }
        // Asking, but its requests weren't read, or only the first few were.
        if s.requests.contains(where: { $0.id.hasPrefix("unreadable-") }) || s.requests.count >= SafeBounds.requests
            || (s.requests.isEmpty && s.status == "needs_approval") {
            return .unsure
        }
        return .closed
    }

    /// What the Mac says when the request is no longer open.
    static func isClosed(_ error: any Error) -> Bool {
        let message = error.localizedDescription.lowercased()
        return message.contains("already answered") || message.contains("no longer waiting")
            || message.contains("unknown session") || message.contains("no longer shared")
    }

    /// A write that failed: not sent, unless the line dropped once it was on its way.
    static func notSent(_ error: any Error) -> WatchReply.Outcome {
        if let url = error as? URLError, [.timedOut, .networkConnectionLost].contains(url.code) { return .unknown }
        return .failed(error.localizedDescription)
    }

    /// The Mac named, or the only one when none is.
    private func machineNamed(_ id: String) -> Credentials? {
        let all = backend.machines()
        if id.isEmpty { return all.count == 1 ? all.first : nil }
        return all.first { $0.deviceId == id }
    }

    func handle(_ request: WatchRequest) async -> WatchReply {
        switch request {
        case .refresh:
            return WatchReply(outcome: .listed, payload: await payload())

        case let .answer(machine, session, id, option, allow):
            // A notification from a phone paired with one Mac doesn't name it: look on each.
            let candidates = backend.machines().filter { machine.isEmpty || $0.deviceId == machine }
            guard !candidates.isEmpty else {
                return WatchReply(outcome: .failed("That Mac is no longer paired with your iPhone."), payload: await payload())
            }
            var found: (Credentials, WatchItem)?
            var problem: String?
            var unsure = false
            var onPhone = false
            for c in candidates {
                do {
                    switch Self.lookup(session, id, on: c.deviceId, try await backend.snapshot(c)) {
                    // The very request shown, still open.
                    case .open(let item): found = (c, item)
                    case .onPhone: onPhone = true
                    case .unsure: unsure = true
                    case .closed, .elsewhere: break
                    }
                } catch {
                    problem = "Can't reach \(c.host). \(error.localizedDescription)"
                }
                if found != nil { break }
            }
            guard let hit = found else {
                // Nothing sent: it is closed only when every Mac that could have it says so.
                if onPhone { return WatchReply(outcome: .failed("Answer this one on your iPhone."), payload: nil) }
                if let problem { return WatchReply(outcome: .failed(problem), payload: nil) }
                if unsure {
                    return WatchReply(outcome: .failed("Can't tell from here whether it is still open. Answer it on your iPhone."),
                                      payload: nil)
                }
                return WatchReply(outcome: .closed, payload: await payload())
            }
            let (c, open) = hit
            if allow && open.allow == nil {
                return WatchReply(outcome: .failed("This one is too long to allow from the watch. Answer it on your iPhone."),
                                  payload: await payload())
            }
            // The button's option still on offer, for the same kind of answer.
            guard (allow ? open.allow?.id : open.deny?.id) == option else {
                return WatchReply(outcome: .failed("This request changed. Look at it again."), payload: await payload())
            }
            let result: SafeAnswerResult
            do {
                if let confirmed = backend.answerConfirmed {
                    result = try await confirmed(c, session, id, option)
                } else {
                    try await backend.answer(c, session, id, option)
                    result = .confirmed
                }
            } catch {
                return WatchReply(outcome: Self.isClosed(error) ? .closed : Self.notSent(error), payload: await payload())
            }
            switch result {
            case .confirmed: return await written(.answered(allow: allow))
            case .unconfirmed: return await written(.unconfirmed(allow: allow))
            case .closed: return await written(.closed)
            }

        case let .prompt(machine, session, text):
            let text = text.trimmingCharacters(in: .whitespacesAndNewlines)
            guard !text.isEmpty else { return WatchReply(outcome: .failed("Nothing to send."), payload: nil) }
            guard let c = machineNamed(machine) else {
                return WatchReply(outcome: .failed("That Mac is no longer paired with your iPhone."), payload: nil)
            }
            do {
                try await backend.prompt(c, session, text)
            } catch {
                return WatchReply(outcome: Self.notSent(error), payload: nil)
            }
            return await written(.sent)

        case let .lastReply(machine, session):
            guard let c = machineNamed(machine) else {
                return WatchReply(outcome: .failed("That Mac is no longer paired with your iPhone."), payload: nil)
            }
            do {
                let reply = try await backend.lastReply(c, session)
                return WatchReply(outcome: .reply(reply.map { Self.clip($0, Self.replyChars).0 }), payload: nil)
            } catch {
                return WatchReply(outcome: .failed(error.localizedDescription), payload: nil)
            }
        }
    }
}

#if os(iOS) && !targetEnvironment(macCatalyst)
import UIKit
import WatchConnectivity

/// Answers the watch app. Started at launch, so a message from the watch that wakes
/// the app in the background finds it listening.
final class WatchRelay: NSObject, WCSessionDelegate, @unchecked Sendable {
    static let shared = WatchRelay()
    private let core = WatchRelayCore(backend: .live)

    func start() {
        guard WCSession.isSupported() else { return }
        WCSession.default.delegate = self
        WCSession.default.activate()
        // Opening or leaving the app is a moment to bring the watch's count up to date.
        for name in [UIApplication.didEnterBackgroundNotification, UIApplication.willEnterForegroundNotification] {
            NotificationCenter.default.addObserver(forName: name, object: nil, queue: .main) { _ in
                MainActor.assumeIsolated { WatchRelay.shared.refreshWatch() }
            }
        }
    }

    @MainActor private var refreshing = false
    @MainActor private var again = false

    /// Send the watch the list as it is now; one at a time, however often asked.
    @MainActor func refreshWatch() {
        let s = WCSession.default
        guard s.activationState == .activated, s.isPaired, s.isWatchAppInstalled else { return }
        guard !refreshing else { again = true; return }
        refreshing = true
        let core = core
        Task { @MainActor in
            let task = UIApplication.shared.beginBackgroundTask(withName: "watch-list", expirationHandler: nil)
            repeat {
                again = false
                Self.publish(await core.payload())
            } while again
            refreshing = false
            UIApplication.shared.endBackgroundTask(task)
        }
    }

    /// The reply handler WatchConnectivity gives (not marked Sendable; called once).
    private struct Reply: @unchecked Sendable {
        let send: (Data) -> Void
    }

    func session(_ session: WCSession, didReceiveMessageData messageData: Data,
                 replyHandler: @escaping (Data) -> Void) {
        let reply = Reply(send: replyHandler)
        guard let request = WatchWire.decode(WatchRequest.self, messageData) else {
            reply.send(WatchWire.encode(WatchReply(outcome: .failed("Update Styrman on your iPhone."))))
            return
        }
        let core = core
        Task { @MainActor in
            // Woken in the background for this: stay up until the Mac has answered.
            let task = UIApplication.shared.beginBackgroundTask(withName: "watch", expirationHandler: nil)
            let answer = await core.handle(request)
            reply.send(WatchWire.encode(answer))
            if let payload = answer.payload { Self.publish(payload) }
            UIApplication.shared.endBackgroundTask(task)
        }
    }

    /// Queued by the watch when the phone couldn't be reached: the list comes back as
    /// application context (the complication's count).
    func session(_ session: WCSession, didReceiveUserInfo userInfo: [String: Any] = [:]) {
        guard userInfo[WatchWire.key] as? String == "refresh" else { return }
        Task { @MainActor in self.refreshWatch() }
    }

    static func publish(_ payload: WatchPayload) {
        let s = WCSession.default
        guard s.activationState == .activated, s.isPaired, s.isWatchAppInstalled else { return }
        try? s.updateApplicationContext([WatchWire.key: WatchWire.encode(payload)])
    }

    func session(_ session: WCSession, activationDidCompleteWith activationState: WCSessionActivationState,
                 error: (any Error)?) {}
    func sessionDidBecomeInactive(_ session: WCSession) {}
    /// A different watch was paired: listen for it.
    func sessionDidDeactivate(_ session: WCSession) { session.activate() }
}
#endif
