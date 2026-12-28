// What the iPhone and the Apple Watch app say to each other over WatchConnectivity.
// The watch opens no connection of its own: it asks the phone (see `WatchRelay`),
// which asks the Mac. Foundation only: compiled into the phone app and the watch app.

import Foundation

/// One thing that needs you, as the watch lists it.
struct WatchItem: Codable, Hashable, Identifiable, Sendable {
    enum Kind: String, Codable, Sendable {
        /// Allow / Deny.
        case approval
        /// A question with choices, or a request the watch can't show: answered on the phone.
        case question
        /// Finished and waiting for your message.
        case yourTurn = "your_turn"
        /// Stopped with an error.
        case error
    }

    struct Option: Codable, Hashable, Sendable {
        let id: String
        let label: String
    }

    let kind: Kind
    /// The Mac it is on (`Credentials.deviceId`).
    let machine: String
    let session: String
    /// "Claude", "Codex", "agy", …
    let agent: String
    let repo: String
    let name: String?
    /// One short line for the list: the command, the question or the state.
    let line: String
    /// The request this item is about: answers are sent for this id only.
    let request: String?
    /// The whole request for the approval screen: its text and its details.
    let text: String?
    /// Offered only when `text` is the whole request, details included.
    let allow: Option?
    let deny: Option?
    let acceptsPrompts: Bool

    var id: String { "\(machine)/\(session)/\(request ?? kind.rawValue)" }
    var title: String { name.map { $0.isEmpty ? repo : $0 } ?? repo }
}

struct WatchPayload: Codable, Equatable, Sendable {
    var items: [WatchItem]
    /// Things that need you beyond `items` (left out to keep the message small).
    var more: Int = 0
    /// Macs that couldn't be reached, by host name.
    var unreachable: [String] = []
    /// No Mac is paired with the phone.
    var unpaired = false
    /// When the phone began asking the Macs: a list begun later wins.
    var atMs: Int64

    var count: Int { items.count + more }
}

/// What the watch asks the phone.
enum WatchRequest: Codable, Equatable, Sendable {
    case refresh
    /// `allow` says which button was pressed, so a reused option id can't flip it.
    case answer(machine: String, session: String, request: String, option: String, allow: Bool)
    case prompt(machine: String, session: String, text: String)
    case lastReply(machine: String, session: String)

    /// Changes something on a Mac: never repeated on its own.
    var writes: Bool {
        switch self {
        case .answer, .prompt: true
        case .refresh, .lastReply: false
        }
    }
}

/// The phone's answer: what happened, and the list as it is now.
struct WatchReply: Codable, Equatable, Sendable {
    enum Outcome: Codable, Equatable, Sendable {
        case listed
        case answered(allow: Bool)
        /// The Mac took it but the agent hasn't confirmed it took effect.
        case unconfirmed(allow: Bool)
        /// Already answered, expired or gone: nothing was sent.
        case closed
        case sent
        case reply(String?)
        /// Not sent.
        case failed(String)
        /// No word back from the phone: it may or may not have reached the Mac.
        case unknown

        /// What the watch says about it.
        var summary: String {
            switch self {
            case .listed: "Up to date"
            case .answered(let allow): allow ? "Allowed ✓" : "Denied ✓"
            case .unconfirmed(let allow):
                "\(allow ? "Allow" : "Deny") reached the Mac, but the agent hasn't confirmed it. Check on your iPhone."
            case .closed: "Already answered or expired. Nothing was sent."
            case .sent: "Sent ✓"
            case .reply(let text): text ?? "No reply to show."
            case .failed(let message): "Not sent: \(message)"
            case .unknown: "No word from your iPhone, so it may have been sent. Check on your iPhone before trying again."
            }
        }

        /// The request is no longer open, whoever answered it.
        var answeredOrClosed: Bool {
            switch self {
            case .answered, .unconfirmed, .closed: true
            default: false
            }
        }

        /// Done with: nothing more to press (an unknown outcome isn't tried again).
        var settled: Bool {
            if case .failed = self { return false }
            return true
        }
    }

    var outcome: Outcome
    /// Left out when the Macs were slow to list after a write: the outcome comes first.
    var payload: WatchPayload?
    /// When the phone finished a write: lists begun before it are out of date.
    var atMs: Int64? = nil
}

enum WatchWire {
    static let key = "styrman"

    static func encode<T: Encodable>(_ value: T) -> Data {
        (try? JSONEncoder().encode(value)) ?? Data()
    }

    static func decode<T: Decodable>(_ type: T.Type, _ data: Data) -> T? {
        try? JSONDecoder().decode(type, from: data)
    }
}

/// Spoken approvals: what was said, as a decision to confirm on screen.
enum WatchVoice {
    private static let allowWords: Set<String> = ["allow", "allowed", "yes", "approve", "approved", "ok", "okay"]
    private static let denyWords: Set<String> = ["deny", "denied", "no", "reject", "rejected", "decline", "stop"]

    /// "Don't allow" is not an allow: anything negated is asked again.
    private static let negations: Set<String> = ["don", "dont", "not", "never", "t"]

    /// true for allow, false for deny, nil when it is neither, both or negated.
    static func decision(from said: String) -> Bool? {
        let words = said.lowercased()
            .replacingOccurrences(of: "’", with: "'")
            .components(separatedBy: CharacterSet.letters.inverted)
            .filter { !$0.isEmpty }
        guard !words.contains(where: { negations.contains($0) }) else { return nil }
        let allow = words.contains { allowWords.contains($0) }
        let deny = words.contains { denyWords.contains($0) }
        guard allow != deny else { return nil }
        return allow
    }
}
