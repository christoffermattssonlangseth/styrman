// What Siri and the Action button say: the Mac's `/v1/status-line`, the last answer
// kept for when the Mac can't be reached, and sending words to the Lead.

import Foundation

/// styrd's `StatusLine`. Every field may be read aloud.
struct StatusLine: Codable, Equatable, Sendable {
    struct Oldest: Codable, Equatable, Sendable {
        let session: String
        let request: String
        let spoken: String
        let sinceMs: Int64

        enum CodingKeys: String, CodingKey {
            case session, request, spoken
            case sinceMs = "since_ms"
        }
    }

    var text: String
    var needsYou: Int
    var lead: String?
    var oldest: Oldest?
    var atMs: Int64

    enum CodingKeys: String, CodingKey {
        case text, lead, oldest
        case needsYou = "needs_you"
        case atMs = "at_ms"
    }

    init(text: String, needsYou: Int = 0, lead: String? = nil, oldest: Oldest? = nil, atMs: Int64 = 0) {
        self.text = text
        self.needsYou = needsYou
        self.lead = lead
        self.oldest = oldest
        self.atMs = atMs
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        text = try c.decode(String.self, forKey: .text)
        needsYou = try c.decodeIfPresent(Int.self, forKey: .needsYou) ?? 0
        lead = try c.decodeIfPresent(String.self, forKey: .lead)
        oldest = try c.decodeIfPresent(Oldest.self, forKey: .oldest)
        atMs = try c.decodeIfPresent(Int64.self, forKey: .atMs) ?? 0
    }
}

/// The sentences themselves.
enum SiriAnswer {
    static let notPaired = "Open Styrman and pair it with your Mac first."

    static func needs(_ line: StatusLine, now: Date = .now) -> String {
        guard let oldest = line.oldest else {
            if line.needsYou == 0 { return "Nothing needs you." }
            let what = line.needsYou == 1 ? "1 thing needs" : "\(line.needsYou) things need"
            return "No question is waiting, but \(what) you. Open Styrman to see."
        }
        let minutes = Int(max(0, now.timeIntervalSince1970 - Double(oldest.sinceMs) / 1000) / 60)
        let waited = switch minutes {
        case 0: "just now"
        case 1: "for 1 minute"
        case 2..<120: "for \(minutes) minutes"
        default: "for \(minutes / 60) hours"
        }
        var out = "\(oldest.spoken) Waiting \(waited)."
        let more = line.needsYou - 1
        if more > 0 { out += " \(more) more after that." }
        return out
    }

    /// An answer from before, said as such.
    static func lastKnown(_ text: String, at date: Date, now: Date = .now) -> String {
        let time = Calendar.current.isDate(date, inSameDayAs: now)
            ? date.formatted(date: .omitted, time: .shortened)
            : date.formatted(date: .abbreviated, time: .shortened)
        return "I couldn't reach your Mac. Last known at \(time): \(text)"
    }
}

enum SiriStatus {
    /// Siri gives up on a slow answer, so this stays short.
    private static let timeout: TimeInterval = 6

    enum Failure: Error { case unreachable, outdated, refused }

    struct Reached: Sendable {
        let line: StatusLine
        /// The pairing with the address that answered.
        let machine: Credentials
    }

    /// The paired address and the Mac's Tailscale addresses, asked at once.
    static func fetch(_ c: Credentials) async throws -> Reached {
        let urls = [c.wsURL] + (c.tailscaleURLs ?? [])
        return try await withThrowingTaskGroup(of: Result<Reached, Failure>.self) { group in
            for url in urls {
                group.addTask { await ask(c, at: url) }
            }
            var failure = Failure.unreachable
            for try await result in group {
                switch result {
                case .success(let reached):
                    group.cancelAll()
                    return reached
                case .failure(let f):
                    if f != .unreachable { failure = f }
                }
            }
            throw failure
        }
    }

    private static func ask(_ c: Credentials, at url: URL) async -> Result<Reached, Failure> {
        let machine = Credentials(wsURL: url, token: c.token, deviceId: c.deviceId, host: c.host)
        var r = URLRequest(url: machine.httpBase.appending(path: "v1/status-line"))
        r.setValue("Bearer \(c.token)", forHTTPHeaderField: "Authorization")
        r.timeoutInterval = timeout
        guard let (data, response) = try? await SiriTransport.data(for: r) else {
            return .failure(.unreachable)
        }
        switch (response as? HTTPURLResponse)?.statusCode {
        case 200:
            guard let line = try? JSONDecoder().decode(StatusLine.self, from: data) else {
                return .failure(.outdated)
            }
            return .success(Reached(line: line, machine: machine))
        case 404: return .failure(.outdated)
        case 401, 403: return .failure(.refused)
        default: return .failure(.unreachable)
        }
    }

    // MARK: The last answer, for when the Mac is out of reach

    private static func key(_ device: String) -> String { "siriStatusLine.\(device)" }

    static func remember(_ line: StatusLine, device: String, in defaults: UserDefaults = .standard) {
        defaults.set(try? JSONEncoder().encode(line), forKey: key(device))
    }

    static func remembered(device: String, in defaults: UserDefaults = .standard) -> StatusLine? {
        defaults.data(forKey: key(device)).flatMap { try? JSONDecoder().decode(StatusLine.self, from: $0) }
    }

    /// What to say about the shown Mac: `say` of its answer now, or of the last one.
    static func answer(_ say: (StatusLine) -> String) async -> String {
        guard let c = CredentialStore.load() else { return SiriAnswer.notPaired }
        do {
            let line = try await fetch(c).line
            remember(line, device: c.deviceId)
            return say(line)
        } catch Failure.outdated {
            return "Update Styrman on your Mac to use this."
        } catch Failure.refused {
            return "Your Mac refused this phone. Open Styrman to check the pairing."
        } catch {
            guard let old = remembered(device: c.deviceId), old.atMs > 0 else {
                return "I couldn't reach your Mac."
            }
            return SiriAnswer.lastKnown(say(old), at: Date(timeIntervalSince1970: Double(old.atMs) / 1000))
        }
    }

    // MARK: Telling the Lead

    /// Send `text` to the running Lead of the Mac the app is showing. Never another
    /// Mac's: its Lead runs other work, and the speaker couldn't tell.
    static func tellLead(
        _ text: String,
        paired: Paired = CredentialStore.loadAll(),
        fetch: @Sendable (Credentials) async throws -> Reached = { try await SiriStatus.fetch($0) },
        send: @Sendable (Credentials, String, String) async throws -> Void = { machine, lead, text in
            try await QuickAnswer.reply(machine, session: lead, text: text) {
                try await SiriTransport.data(for: $0)
            }
        }
    ) async -> String {
        let text = text.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !text.isEmpty else { return "There was nothing to send." }
        guard let shown = paired.shown else { return SiriAnswer.notPaired }
        let name = shown.host
        let target: Reached
        do {
            target = try await fetch(shown)
        } catch Failure.outdated {
            return "Update Styrman on \(name) to use this. Nothing was sent."
        } catch Failure.refused {
            return "\(name) refused this phone, so nothing was sent."
        } catch {
            return "I couldn't reach \(name), so nothing was sent."
        }
        guard let lead = target.line.lead else {
            return "The Lead isn't running on \(name), so nothing was sent."
        }
        // One attempt only: trying another address could send it twice.
        do {
            try await send(target.machine, lead, text)
            return "Sent to the Lead on \(name)."
        } catch let error as QuickAnswer.Failure {
            return "Not sent. \(error.localizedDescription)"
        } catch {
            return "I couldn't confirm that was sent. Check Styrman before saying it again."
        }
    }
}
