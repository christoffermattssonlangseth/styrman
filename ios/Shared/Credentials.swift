// Shared by the app and its notification extension: the device's credentials for
// the Mac, and the two small HTTP calls that answer an approval from a notification.

import Foundation
import Security

struct Credentials: Codable, Equatable, Sendable {
    let wsURL: URL
    let token: String
    let deviceId: String
    let host: String
    /// The local-network fallback for when Tailscale is down: `wss://` URLs, served
    /// with the self-signed certificate whose SHA-256 (hex) is `lanCert`. Learned
    /// from the Mac over Tailscale, so only that certificate is trusted.
    var lanURLs: [URL]? = nil
    var lanCert: String? = nil
    /// The same phone API by the Mac's Tailscale address, learned from the Mac: tried
    /// when `wsURL`'s name doesn't lead there (public DNS can answer `*.ts.net` names).
    var tailscaleURLs: [URL]? = nil

    /// http(s)://host:port/ of the Mac's phone API.
    var httpBase: URL { Self.httpBase(of: wsURL) }

    static func httpBase(of wsURL: URL) -> URL {
        var c = URLComponents(url: wsURL, resolvingAgainstBaseURL: false)!
        c.scheme = c.scheme == "wss" ? "https" : "http"
        c.path = "/"
        return c.url!
    }
}

/// The machines this phone is paired with, and the one the app shows.
struct Paired: Codable, Equatable, Sendable {
    var machines: [Credentials] = []
    /// The shown machine's `deviceId`.
    var current: String?

    var shown: Credentials? { machines.first { $0.deviceId == current } ?? machines.first }

    /// Add a pairing (a Mac paired again replaces its old entry) and show it.
    mutating func add(_ c: Credentials) {
        machines.removeAll { $0.deviceId == c.deviceId || $0.wsURL == c.wsURL }
        machines.append(c)
        current = c.deviceId
    }

    mutating func update(_ c: Credentials) {
        if let i = machines.firstIndex(where: { $0.deviceId == c.deviceId }) { machines[i] = c }
    }

    mutating func remove(_ deviceId: String) {
        machines.removeAll { $0.deviceId == deviceId }
        if current == deviceId { current = machines.first?.deviceId }
    }
}

/// Device credentials in the Keychain (this device only, available after first unlock).
/// Stored in the app's own keychain group, which the notification extension shares.
enum CredentialStore {
    private static func info(_ key: String) -> String? {
        (Bundle.main.object(forInfoDictionaryKey: key) as? String).flatMap { $0.isEmpty || $0.hasPrefix("$(") ? nil : $0 }
    }
    /// The app's bundle id, also from the extension (same value as before, so existing pairings stay).
    private static var service: String { info("StyrmanAppBundleID") ?? Bundle.main.bundleIdentifier ?? "styrman" }
    private static var group: String? { info("StyrmanKeychainGroup") }
    /// Before several machines: one Mac's credentials.
    private static let single = "daemon"
    private static let all = "daemons"

    private static func base(_ account: String) -> [String: Any] {
        var q: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: service,
            kSecAttrAccount as String: account,
        ]
        if let group { q[kSecAttrAccessGroup as String] = group }
        return q
    }

    private static func read(_ account: String) -> Data? {
        var q = base(account)
        q[kSecReturnData as String] = true
        var out: AnyObject?
        guard SecItemCopyMatching(q as CFDictionary, &out) == errSecSuccess else { return nil }
        return out as? Data
    }

    /// Every paired machine (a phone paired before several machines has its one Mac).
    static func loadAll() -> Paired {
        if let data = read(all), let p = try? JSONDecoder().decode(Paired.self, from: data) { return p }
        if let data = read(single), let c = try? JSONDecoder().decode(Credentials.self, from: data) {
            return Paired(machines: [c], current: c.deviceId)
        }
        return Paired()
    }

    /// The machine the app shows.
    static func load() -> Credentials? { loadAll().shown }

    /// Written in place (never deleted first), so a failed write or a crash keeps
    /// the pairings there were; the old single-Mac item goes only once the list is in.
    static func saveAll(_ p: Paired) throws {
        guard !p.machines.isEmpty else {
            SecItemDelete(base(all) as CFDictionary)
            SecItemDelete(base(single) as CFDictionary)
            return
        }
        let data = try JSONEncoder().encode(p)
        var status = SecItemUpdate(base(all) as CFDictionary, [kSecValueData as String: data] as CFDictionary)
        if status == errSecItemNotFound {
            var add = base(all)
            add[kSecAttrAccessible as String] = kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly
            add[kSecValueData as String] = data
            status = SecItemAdd(add as CFDictionary, nil)
        }
        guard status == errSecSuccess else { throw NSError(domain: NSOSStatusErrorDomain, code: Int(status)) }
        SecItemDelete(base(single) as CFDictionary)
    }

    static func change(_ edit: (inout Paired) -> Void) throws {
        var p = loadAll()
        edit(&p)
        try saveAll(p)
    }

    /// Which machine a session is on: the one named (`deviceId`), the only one, or
    /// the one that knows it (asked all at once).
    static func machine(for session: String, named: String? = nil, timeout: TimeInterval = 8) async -> Credentials? {
        let machines = loadAll().machines
        if let named, let c = machines.first(where: { $0.deviceId == named }) { return c }
        if machines.count <= 1 { return machines.first }
        return await withTaskGroup(of: Credentials?.self) { group in
            for c in machines {
                group.addTask { (try? await QuickAnswer.brief(c, session: session, timeout: timeout)) != nil ? c : nil }
            }
            for await found in group where found != nil {
                group.cancelAll()
                return found
            }
            return nil
        }
    }
}

/// Answering an approval straight from its notification (styrd's `/v1/permission/…`).
enum QuickAnswer {
    struct Option: Decodable, Sendable {
        let id: String
        let kind: String
        let label: String
    }

    struct Question: Decodable, Equatable, Sendable {
        struct Choice: Decodable, Equatable, Sendable { let label: String; let description: String? }
        let question: String
        let header: String?
        let multiSelect: Bool?
        let options: [Choice]
    }

    struct Details: Decodable, Sendable {
        let open: Bool
        let agent: String
        let repo: String
        /// The command for shell tools, else the tool's one-line title.
        let text: String
        let options: [Option]
        let questions: [Question]?

        var allowOnce: Option? { options.first { $0.kind == "allow_once" } }
        var allowAlways: Option? { options.first { $0.kind == "allow_always" } }
        var deny: Option? { options.first { $0.kind == "reject_once" } ?? options.first { $0.kind == "reject_always" } }
    }

    enum Failure: LocalizedError {
        case status(Int, String)
        var errorDescription: String? {
            switch self {
            case .status(_, let message): message
            }
        }
    }

    private static func request(_ c: Credentials, session: String, request: String, timeout: TimeInterval = 8) -> URLRequest {
        var r = URLRequest(url: c.httpBase.appending(path: "v1/permission").appending(path: session).appending(path: request))
        r.setValue("Bearer \(c.token)", forHTTPHeaderField: "Authorization")
        r.timeoutInterval = timeout
        return r
    }

    private static func check(_ data: Data, _ resp: URLResponse) throws {
        let status = (resp as? HTTPURLResponse)?.statusCode ?? 0
        guard status == 200 else {
            let message = (try? JSONDecoder().decode([String: String].self, from: data))?["error"]
                ?? "The Mac answered with an error (\(status))."
            throw Failure.status(status, message)
        }
    }

    /// A session in a few words (styrd's `/v1/brief/{session}`), to make a notification
    /// say which session it's about and what it said.
    struct Brief: Decodable, Sendable {
        let agent: String
        let repo: String
        /// Your latest message to it: tells sessions in the same folder apart.
        let asked: String?
        /// What it's doing or last said, first line.
        let line: String?
        let status: String
        /// Whether a message from the phone reaches it (older Macs don't say).
        let acceptsPrompts: Bool?
        /// The options its latest answer ends with (a `Next:` list); older Macs don't say.
        let nextSteps: [String]?
        /// The turn (its `turn-<seq>` number) those options belong to; Macs that can
        /// refuse a stale choice say so here, older ones don't.
        let nextStepsTurn: UInt64?
        let answer: String?
        let answerTruncated: Bool?

        enum CodingKeys: String, CodingKey {
            case agent, repo, asked, line, status
            case acceptsPrompts = "accepts_prompts"
            case nextSteps = "next_steps"
            case nextStepsTurn = "next_steps_turn"
            case answer
            case answerTruncated = "answer_truncated"
        }
    }

    /// A reply typed into a notification (styrd's `/v1/prompt/{session}`).
    /// `turn` is set for a next-step button: the Mac refuses it once that turn is no longer
    /// the session's latest, or when the choice was already sent. Older Macs ignore it.
    static func reply(
        _ c: Credentials, session: String, text: String, turn: UInt64? = nil,
        send: (URLRequest) async throws -> (Data, URLResponse) = { try await URLSession.shared.data(for: $0) }
    ) async throws {
        var r = URLRequest(url: c.httpBase.appending(path: "v1/prompt").appending(path: session))
        r.setValue("Bearer \(c.token)", forHTTPHeaderField: "Authorization")
        r.timeoutInterval = 10
        r.httpMethod = "POST"
        r.setValue("application/json", forHTTPHeaderField: "Content-Type")
        r.httpBody = try JSONEncoder().encode(ReplyBody(text: text, turn: turn))
        let (data, resp) = try await send(r)
        try check(data, resp)
    }

    struct ReplyBody: Encodable, Equatable {
        let text: String
        var turn: UInt64?
    }

    static func brief(_ c: Credentials, session: String, expanded: Bool = false,
                      turn: UInt64? = nil, timeout: TimeInterval = 8) async throws -> Brief {
        let base = c.httpBase.appending(path: "v1/brief").appending(path: session)
        var url = base
        if expanded {
            var query = [URLQueryItem(name: "expanded", value: "true")]
            if let turn { query.append(.init(name: "turn", value: String(turn))) }
            url = base.appending(queryItems: query)
        }
        var r = URLRequest(url: url)
        r.setValue("Bearer \(c.token)", forHTTPHeaderField: "Authorization")
        r.timeoutInterval = timeout
        let (data, resp) = try await URLSession.shared.data(for: r)
        try check(data, resp)
        return try JSONDecoder().decode(Brief.self, from: data)
    }

    static func details(_ c: Credentials, session: String, request: String,
                        timeout: TimeInterval = 8) async throws -> Details {
        let (data, resp) = try await URLSession.shared.data(for: Self.request(c, session: session, request: request, timeout: timeout))
        try check(data, resp)
        return try JSONDecoder().decode(Details.self, from: data)
    }

    private struct AnswerStatus: Decodable {
        let confirmed: Bool?
    }

    @discardableResult
    static func answer(_ c: Credentials, session: String, request: String, option: String) async throws -> Bool {
        var r = Self.request(c, session: session, request: request)
        r.httpMethod = "POST"
        r.setValue("application/json", forHTTPHeaderField: "Content-Type")
        r.httpBody = try JSONEncoder().encode(["option": option])
        let (data, resp) = try await URLSession.shared.data(for: r)
        try check(data, resp)
        // An older daemon doesn't report it: its answers count as confirmed, as before.
        return (try? JSONDecoder().decode(AnswerStatus.self, from: data).confirmed ?? true) ?? true
    }
}
