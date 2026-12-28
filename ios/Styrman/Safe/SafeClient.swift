// How the safe screen reaches a Mac: the paired name, then its Tailscale address,
// then the local network (as the app's connection does, without any of it).
// `GET /v1/safe` where it can; a Mac that doesn't have it yet, or an address iOS
// only allows a WebSocket to, is read over `/v1/ws` with the messages it has
// always understood.

import Foundation

struct SafeRoute: Equatable, Sendable {
    let socket: URL
    /// nil: iOS refuses plain HTTP to this address, so everything goes over `socket`.
    let http: URL?
    /// The local network's self-signed certificate, the only one trusted there.
    var pin: LanRoute? = nil

    static func all(_ c: Credentials) -> [SafeRoute] {
        var routes = [SafeRoute(socket: c.wsURL, http: isTailscaleIP(c.wsURL) ? nil : c.httpBase)]
        routes += (c.tailscaleURLs ?? []).filter { $0 != c.wsURL }.map { SafeRoute(socket: $0, http: nil) }
        if let lan = LanRoute(credentials: c) {
            routes += lan.urls.map { SafeRoute(socket: $0, http: Credentials.httpBase(of: $0), pin: lan) }
        }
        return routes
    }

    static func isTailscaleIP(_ url: URL) -> Bool {
        let parts = (url.host() ?? "").split(separator: ".").compactMap { UInt8($0) }
        return url.scheme == "ws" && parts.count == 4 && parts[0] == 100 && parts[1] & 0xc0 == 64
    }
}

protocol SafeSocket: Sendable {
    func send(_ text: String) async throws
    func receive() async throws -> String
    func close()
}

/// The network itself (replaced in tests).
struct SafeWire: Sendable {
    var http: @Sendable (URLRequest, LanRoute?) async throws -> (Data, Int)
    var socket: @Sendable (URLRequest, LanRoute?) -> any SafeSocket

    static let live = SafeWire(
        http: { request, pin in
            let session = LiveSafeSocket.session(pin)
            defer { session.finishTasksAndInvalidate() }
            let (data, response) = try await session.data(for: request)
            return (data, (response as? HTTPURLResponse)?.statusCode ?? 0)
        },
        socket: { LiveSafeSocket($0, pin: $1) })
}

private final class LiveSafeSocket: SafeSocket, @unchecked Sendable {
    private let session: URLSession
    private let task: URLSessionWebSocketTask

    static func session(_ pin: LanRoute?) -> URLSession {
        let pinner = pin.map { route in
            let pinner = LanPinner()
            pinner.pin(route)
            return pinner
        }
        return URLSession(configuration: .ephemeral, delegate: pinner, delegateQueue: nil)
    }

    init(_ request: URLRequest, pin: LanRoute?) {
        session = Self.session(pin)
        task = session.webSocketTask(with: request)
        // One session's recent history; more than this is left to the Mac.
        task.maximumMessageSize = 8 * 1024 * 1024
        task.resume()
    }

    func send(_ text: String) async throws { try await task.send(.string(text)) }

    func receive() async throws -> String {
        switch try await task.receive() {
        case .string(let text): text
        case .data(let data): String(decoding: data, as: UTF8.self)
        @unknown default: ""
        }
    }

    func close() {
        task.cancel(with: .goingAway, reason: nil)
        session.invalidateAndCancel()
    }
}

/// The same bounds as the Mac's `/v1/safe`, for what is read over the socket.
enum SafeBounds {
    static let text = 8_000
    static let questionsBytes = 16_000
    static let label = 200
    static let options = 8
    static let reply = 16_000
    static let sessions = 100
    static let asking = 20
    static let requests = 8

    static func clip(_ text: String, _ max: Int) -> (String, Bool) {
        let cut = String(text.unicodeScalars.prefix(max))
        return (cut, cut.unicodeScalars.count < text.unicodeScalars.count)
    }

    static func request(id: String, tool: ToolInfo, options: [PermissionOption]) -> SafeSnapshot.Request {
        let command = tool.kind == .execute
            ? ["command", "CommandLine", "Command"].lazy.compactMap { tool.input[$0]?.string }.first
            : nil
        var (text, truncated) = clip(command ?? tool.title, Self.text)
        var questions: [QuickAnswer.Question]?
        var detail: String?
        let encoder = JSONEncoder()
        encoder.outputFormatting = [.sortedKeys, .prettyPrinted]
        if tool.name == "AskUserQuestion", let raw = tool.input["questions"],
           let data = try? JSONEncoder().encode(raw) {
            if data.count <= questionsBytes {
                questions = try? JSONDecoder().decode([QuickAnswer.Question].self, from: data)
            } else {
                truncated = true
            }
        } else if tool.input != .null, let data = try? encoder.encode(tool.input) {
            let (cut, was) = clip(String(decoding: data, as: UTF8.self), Self.text)
            detail = cut
            truncated = truncated || was
        }
        let offered = options.filter { !$0.id.hasPrefix("key-") }.prefix(Self.options).map {
            let (label, was) = clip($0.label, Self.label)
            truncated = truncated || was
            return SafeSnapshot.Option(id: $0.id, kind: $0.kind.rawValue, label: label)
        }
        return SafeSnapshot.Request(id: id, text: text, detail: detail, truncated: truncated,
                                    options: offered, questions: questions)
    }

    /// The requests still open after `events`, oldest first.
    static func open(_ events: [Event]) -> [SafeSnapshot.Request] {
        var open: [SafeSnapshot.Request] = []
        for event in events.sorted(by: { $0.seq < $1.seq }) {
            switch event.kind {
            case .permissionRequested(let id, let tool, _, let options, _, _, _):
                open.removeAll { $0.id == id }
                open.append(request(id: id, tool: tool, options: options))
            case .permissionResolved(let id, _, _, _):
                open.removeAll { $0.id == id }
            default: break
            }
        }
        return open
    }

    static func lastReply(_ events: [Event]) -> String? {
        var reply: String?
        for event in events.sorted(by: { $0.seq < $1.seq }) {
            switch event.kind {
            case .userMessage: reply = nil
            case .assistantMessage(_, let text, let delta): reply = delta ? (reply ?? "") + text : text
            case .turnEnded(_, let last?): reply = last
            default: break
            }
        }
        return reply
    }
}

struct SafeClient: Sendable {
    var wire: SafeWire = .live
    /// The route that last worked, per machine: tried first.
    private let preferred = Preferred()

    private final class Preferred: @unchecked Sendable {
        private let lock = NSLock()
        private var routes: [String: URL] = [:]
        subscript(device: String) -> URL? {
            get { lock.withLock { routes[device] } }
            set { lock.withLock { routes[device] = newValue } }
        }
    }

    init(wire: SafeWire = .live) { self.wire = wire }

    private static func refused(_ message: String, status: Int = 0) -> QuickAnswer.Failure {
        .status(status, message)
    }

    /// Try each route until one gets an answer. A refusal is an answer.
    private func each<T: Sendable>(_ c: Credentials,
                                   _ body: (SafeRoute) async throws -> T) async throws -> T {
        var routes = SafeRoute.all(c)
        if let last = preferred[c.deviceId], let i = routes.firstIndex(where: { $0.socket == last }) {
            routes.insert(routes.remove(at: i), at: 0)
        }
        var failure: any Error = URLError(.cannotConnectToHost)
        for route in routes {
            do {
                let value = try await body(route)
                preferred[c.deviceId] = route.socket
                return value
            } catch let refusal as QuickAnswer.Failure {
                throw refusal
            } catch {
                try Task.checkCancellation()
                failure = error
            }
        }
        throw failure
    }

    /// A route that answers right now, to send something on exactly once: trying
    /// the next one after a failed send could deliver a message twice.
    private func reach(_ c: Credentials) async throws -> SafeRoute {
        try await each(c) { route in
            if let base = route.http {
                var r = URLRequest(url: base.appending(path: "v1/health"))
                r.timeoutInterval = 4
                _ = try await wire.http(r, route.pin)
            } else {
                try await talk(c, route) { _ in }
            }
            return route
        }
    }

    // MARK: HTTP

    private func http(_ c: Credentials, _ route: SafeRoute, _ base: URL, path: String,
                      query: [URLQueryItem] = [], body: [String: String]? = nil) async throws -> (Data, Int) {
        var url = base.appending(path: path)
        if !query.isEmpty { url.append(queryItems: query) }
        var r = URLRequest(url: url)
        r.setValue("Bearer \(c.token)", forHTTPHeaderField: "Authorization")
        r.timeoutInterval = 8
        if let body {
            r.httpMethod = "POST"
            r.setValue("application/json", forHTTPHeaderField: "Content-Type")
            r.httpBody = try JSONEncoder().encode(body)
        }
        return try await wire.http(r, route.pin)
    }

    private static func check(_ data: Data, _ status: Int) throws {
        guard status == 200 else {
            let message = (try? JSONDecoder().decode([String: String].self, from: data))?["error"]
                ?? "The Mac answered with an error (\(status))."
            throw refused(message, status: status)
        }
    }

    // MARK: WebSocket

    private struct Talk {
        let socket: any SafeSocket
        var historyWindows = false

        func send(_ message: ClientMsg) async throws {
            try await socket.send(String(decoding: JSONEncoder().encode(message), as: UTF8.self))
        }

        /// The next message this app can read.
        func next() async throws -> ServerMsg {
            while true {
                let text = try await socket.receive()
                if let message = try? JSONDecoder().decode(ServerMsg.self, from: Data(text.utf8)) { return message }
            }
        }

        func sessions() async throws -> [SessionSummary] {
            while true {
                switch try await next() {
                case .sessions(let list), .sessionsCore(let list): return list.filter(\.shared)
                default: continue
                }
            }
        }

        /// A session's newest events, with any older request still open.
        func history(_ session: SessionSummary, tail: UInt32) async throws -> [Event] {
            try await send(.subscribe(session: session.id,
                                      sinceSeq: historyWindows ? 0 : max(session.lastSeq, 200) - 200,
                                      tail: historyWindows ? tail : nil))
            var events: [Event] = []
            while true {
                switch try await next() {
                case .historyWindow(let s, _, _, let more, let complete) where s == session.id:
                    events += more
                    if complete { return events }
                case .events(let s, let more) where s == session.id: events += more
                case .event(let e) where e.session == session.id: events.append(e)
                case .subscribed(let s, _, _) where s == session.id: return events
                case .error(let message, _): throw SafeClient.refused(message)
                default: continue
                }
            }
        }
    }

    /// One connection for one thing, closed afterwards (and after 12 s at most).
    private func talk<T: Sendable>(_ c: Credentials, _ route: SafeRoute,
                                   _ body: (Talk) async throws -> T) async throws -> T {
        var request = URLRequest(url: route.socket)
        request.setValue("Bearer \(c.token)", forHTTPHeaderField: "Authorization")
        request.timeoutInterval = 6
        var talk = Talk(socket: wire.socket(request, route.pin))
        let socket = talk.socket
        let deadline = Task {
            try await Task.sleep(for: .seconds(12))
            socket.close()
        }
        defer {
            deadline.cancel()
            socket.close()
        }
        return try await withTaskCancellationHandler {
            guard case .hello(_, _, _, _, _, _, _, _, _, _, _, _, let windows, _, _, _) = try await talk.next() else {
                throw URLError(.badServerResponse)
            }
            talk.historyWindows = windows
            return try await body(talk)
        } onCancel: {
            socket.close()
        }
    }

    private func socketSnapshot(_ c: Credentials, _ route: SafeRoute) async throws -> SafeSnapshot {
        var list = try await talk(c, route) { try await $0.sessions() }
        list.sort {
            ($0.status == .needsApproval ? 0 : 1, -$0.updatedMs) < ($1.status == .needsApproval ? 0 : 1, -$1.updatedMs)
        }
        var sessions: [SafeSnapshot.Session] = []
        var omitted = 0
        var asked = 0
        for summary in list {
            var requests: [SafeSnapshot.Request] = []
            if summary.status == .needsApproval, asked < SafeBounds.asking {
                asked += 1
                // A connection each, so one that is too large costs only itself.
                do {
                    let events = try await talk(c, route) {
                        _ = try await $0.sessions()
                        return try await $0.history(summary, tail: 1)
                    }
                    requests = Array(SafeBounds.open(events).prefix(SafeBounds.requests))
                } catch {
                    try Task.checkCancellation()
                }
                if requests.isEmpty {
                    requests = [.init(id: "unreadable-\(summary.id)", text: "It is asking something that can't be shown here.",
                                      detail: nil, truncated: nil, options: [], questions: nil)]
                }
            } else if sessions.count >= SafeBounds.sessions {
                omitted += 1
                continue
            }
            sessions.append(.init(
                id: summary.id, agent: summary.agent.displayName,
                repo: SafeBounds.clip(summary.repoName, SafeBounds.label).0,
                name: (summary.name ?? summary.title).map { SafeBounds.clip($0, SafeBounds.label).0 },
                status: summary.status.rawValue, acceptsPrompts: summary.acceptsPrompts, requests: requests))
        }
        return SafeSnapshot(sessions: sessions, omitted: omitted)
    }

    // MARK: What the screen does

    func snapshot(_ c: Credentials) async throws -> SafeSnapshot {
        try await each(c) { route in
            if let base = route.http {
                let (data, status) = try await http(c, route, base, path: "v1/safe")
                // An older Mac.
                if status != 404 {
                    try Self.check(data, status)
                    return try JSONDecoder().decode(SafeSnapshot.self, from: data)
                }
            }
            return try await socketSnapshot(c, route)
        }
    }

    func lastReply(_ c: Credentials, session: String) async throws -> String? {
        let reply: String? = try await each(c) { route in
            if let base = route.http {
                let (data, status) = try await http(c, route, base, path: "v1/brief/\(session)",
                                                    query: [.init(name: "expanded", value: "true")])
                try Self.check(data, status)
                return try JSONDecoder().decode(QuickAnswer.Brief.self, from: data).answer
            }
            return try await talk(c, route) {
                guard let summary = try await $0.sessions().first(where: { $0.id == session }) else {
                    throw Self.refused("That session is no longer shared.")
                }
                return SafeBounds.lastReply(try await $0.history(summary, tail: 50))
            }
        }
        return reply.map {
            let (cut, was) = SafeBounds.clip($0, SafeBounds.reply)
            return was ? cut + "\n… (cut short)" : cut
        }
    }

    func answer(_ c: Credentials, session: String, request: String, option: String) async throws {
        _ = try await answerConfirmed(c, session: session, request: request, option: option)
    }

    /// `answer`, saying whether the agent confirmed it took effect (an older terminal
    /// wrapper may take a menu choice without saying so).
    func answerConfirmed(_ c: Credentials, session: String, request: String,
                         option: String) async throws -> SafeAnswerResult {
        struct Answered: Decodable { let confirmed: Bool? }
        let route = try await reach(c)
        if let base = route.http {
            let (data, status) = try await http(c, route, base, path: "v1/permission/\(session)/\(request)",
                                                body: ["option": option])
            try Self.check(data, status)
            // A Mac too old to say counts as confirmed, as it always did.
            let confirmed = (try? JSONDecoder().decode(Answered.self, from: data))?.confirmed ?? true
            return confirmed ? .confirmed : .unconfirmed
        }
        return try await talk(c, route) { talk in
            guard let summary = try await talk.sessions().first(where: { $0.id == session }) else {
                throw Self.refused("That session is no longer shared.")
            }
            // From its head: what follows is the answer taking effect.
            try await talk.send(.subscribe(session: session, sinceSeq: summary.lastSeq))
            try await talk.send(.resolvePermission(session: session, request: request, option: option))
            while true {
                var events: [Event] = []
                switch try await talk.next() {
                case .event(let e): events = [e]
                case .events(_, let more): events = more
                case .error(let message, _): throw Self.refused(message)
                default: continue
                }
                for event in events where event.session == session {
                    guard case .permissionResolved(let id, let outcome, _, _) = event.kind, id == request else { continue }
                    switch outcome {
                    case .selected: return .confirmed
                    case .sentUnconfirmed: return .unconfirmed
                    // Closed by something else first.
                    case .cancelled, .timedOut: return .closed
                    }
                }
            }
        }
    }

    func prompt(_ c: Credentials, session: String, text: String) async throws {
        let route = try await reach(c)
        if let base = route.http {
            let (data, status) = try await http(c, route, base, path: "v1/prompt/\(session)", body: ["text": text])
            try Self.check(data, status)
            return
        }
        try await talk(c, route) { talk in
            _ = try await talk.sessions()
            try await talk.send(.sendPrompt(session: session, text: text))
            while true {
                switch try await talk.next() {
                case .promptQueued(let s, _, _, _, _) where s == session: return
                case .promptDelivered(let s, _, _, _) where s == session: return
                case .error(let message, _): throw Self.refused(message)
                default: continue
                }
            }
        }
    }
}
