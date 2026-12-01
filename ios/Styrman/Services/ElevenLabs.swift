// Optional read-aloud through ElevenLabs: much more natural than the voices on the
// phone, at the price of an API key (the user's own), per-character cost, and the
// reply's text going to ElevenLabs. The phone calls the API directly; nothing goes
// through the Mac. Any failure falls back to the phone's own voice.

import AVFoundation
import Foundation
import Security

enum ElevenLabs {
    static let base = URL(string: "https://api.elevenlabs.io")!
    /// Their most natural general-purpose model that every plan has.
    static let model = "eleven_multilingual_v2"
    /// Its limit is 10,000 characters a request; a reply is sent in chunks well under it.
    static let chunkLimit = 1_200

    struct Voice: Decodable, Hashable, Identifiable, Sendable {
        let voice_id: String
        let name: String
        let category: String?
        let labels: [String: String]?
        var id: String { voice_id }

        /// "Rachel · American, calm"
        var label: String {
            let extra = [labels?["accent"], labels?["description"] ?? labels?["descriptive"]]
                .compactMap { $0 }.filter { !$0.isEmpty }
            return extra.isEmpty ? name : "\(name) · \(extra.joined(separator: ", "))"
        }
    }

    struct Subscription: Decodable, Sendable {
        let tier: String?
        let character_count: Int?
        let character_limit: Int?
    }

    enum Failure: LocalizedError {
        case noKey, badKey, quota, http(Int, String)
        var errorDescription: String? {
            switch self {
            case .noKey: "No ElevenLabs API key."
            case .badKey: "ElevenLabs didn't accept the API key."
            case .quota: "Your ElevenLabs character quota is used up."
            case .http(let code, let msg): "ElevenLabs: \(msg.isEmpty ? "error \(code)" : msg)"
            }
        }
    }

    // MARK: Settings

    static var enabled: Bool {
        get { UserDefaults.standard.bool(forKey: "voice.eleven.on") && KeyStore.load() != nil }
        set { UserDefaults.standard.set(newValue, forKey: "voice.eleven.on") }
    }

    static func voiceKey(_ agent: AgentKind) -> String { "voice.eleven.\(agent.rawValue)" }
    static func chosenVoice(_ agent: AgentKind) -> String? { UserDefaults.standard.string(forKey: voiceKey(agent)) }
    static func choose(_ id: String?, for agent: AgentKind) { UserDefaults.standard.set(id, forKey: voiceKey(agent)) }

    /// The voice an agent reads with: the chosen one, else a different one per agent
    /// from the account's voices (premade ones first).
    static func voice(for agent: AgentKind, among voices: [Voice]) -> String? {
        if let id = chosenVoice(agent) { return id }
        guard !voices.isEmpty else { return nil }
        let index = VoiceChoice.agents.firstIndex(of: agent) ?? 0
        return voices[index % voices.count].voice_id
    }

    // MARK: API

    private static func request(_ path: String, key: String) -> URLRequest {
        var r = URLRequest(url: base.appending(path: path))
        r.setValue(key, forHTTPHeaderField: "xi-api-key")
        r.timeoutInterval = 30
        return r
    }

    private static func check(_ data: Data, _ resp: URLResponse) throws {
        guard let http = resp as? HTTPURLResponse else { return }
        guard !(200..<300).contains(http.statusCode) else { return }
        let text = String(data: data, encoding: .utf8) ?? ""
        if http.statusCode == 401 {
            throw text.contains("quota") ? Failure.quota : Failure.badKey
        }
        // {"detail": {"status": "...", "message": "..."}} or {"detail": "..."}
        let obj = try? JSONSerialization.jsonObject(with: data) as? [String: Any]
        let detail = obj?["detail"]
        let message = (detail as? [String: Any])?["message"] as? String ?? detail as? String ?? ""
        if message.localizedCaseInsensitiveContains("quota") { throw Failure.quota }
        throw Failure.http(http.statusCode, message)
    }

    static func voices(key: String) async throws -> [Voice] {
        struct Page: Decodable { let voices: [Voice] }
        var r = request("/v2/voices", key: key)
        r.url = r.url.map { $0.appending(queryItems: [URLQueryItem(name: "page_size", value: "100")]) }
        let (data, resp) = try await URLSession.shared.data(for: r)
        try check(data, resp)
        let voices = try JSONDecoder().decode(Page.self, from: data).voices
        // Your own voices first, then the premade ones; each by name.
        return voices.sorted { ($0.category == "premade" ? 1 : 0, $0.name) < ($1.category == "premade" ? 1 : 0, $1.name) }
    }

    static func subscription(key: String) async throws -> Subscription {
        let (data, resp) = try await URLSession.shared.data(for: request("/v1/user/subscription", key: key))
        try check(data, resp)
        return try JSONDecoder().decode(Subscription.self, from: data)
    }

    /// Speech for one chunk, as MP3. The text around it keeps the intonation flowing
    /// across chunks.
    static func speech(_ text: String, voice: String, previous: String?, next: String?, key: String) async throws -> Data {
        var r = request("/v1/text-to-speech/\(voice)", key: key)
        r.url = r.url.map { $0.appending(queryItems: [URLQueryItem(name: "output_format", value: "mp3_44100_128")]) }
        r.httpMethod = "POST"
        r.setValue("application/json", forHTTPHeaderField: "Content-Type")
        r.setValue("audio/mpeg", forHTTPHeaderField: "Accept")
        var body: [String: Any] = ["text": text, "model_id": model]
        if let previous { body["previous_text"] = String(previous.suffix(500)) }
        if let next { body["next_text"] = String(next.prefix(500)) }
        r.httpBody = try JSONSerialization.data(withJSONObject: body)
        let (data, resp) = try await URLSession.shared.data(for: r)
        try check(data, resp)
        return data
    }

    /// Paragraphs joined into chunks of at most `limit` characters (a longer paragraph
    /// is split at sentence ends): few requests, and the first one comes back fast.
    static func chunks(_ paragraphs: [String], limit: Int = chunkLimit) -> [String] {
        var out: [String] = []
        var current = ""
        func flush() { if !current.isEmpty { out.append(current); current = "" } }
        for p in paragraphs {
            let pieces = p.count <= limit ? [p] : sentences(p, limit: limit)
            for piece in pieces {
                // The first chunk is kept short so reading starts quickly.
                let cap = out.isEmpty ? min(limit, 300) : limit
                if !current.isEmpty, current.count + piece.count + 1 > cap { flush() }
                current += current.isEmpty ? piece : "\n" + piece
            }
        }
        flush()
        return out
    }

    private static func sentences(_ text: String, limit: Int) -> [String] {
        var out: [String] = []
        var current = ""
        text.enumerateSubstrings(in: text.startIndex..., options: .bySentences) { s, _, _, _ in
            guard let s else { return }
            if !current.isEmpty, current.count + s.count > limit { out.append(current); current = "" }
            current += s
        }
        if !current.isEmpty { out.append(current) }
        // A single sentence over the limit: cut it hard rather than fail.
        return out.flatMap { s in
            stride(from: 0, to: s.count, by: limit).map { i in
                let a = s.index(s.startIndex, offsetBy: i)
                return String(s[a..<(s.index(a, offsetBy: limit, limitedBy: s.endIndex) ?? s.endIndex)])
            }
        }
    }
}

/// The API key, in this iPhone's keychain (not synced, not in backups).
enum KeyStore {
    private static var base: [String: Any] {
        [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: "com.styrman.elevenlabs",
            kSecAttrAccount as String: "api-key",
        ]
    }

    static func load() -> String? {
        var q = base
        q[kSecReturnData as String] = true
        var out: AnyObject?
        guard SecItemCopyMatching(q as CFDictionary, &out) == errSecSuccess, let data = out as? Data else { return nil }
        return String(data: data, encoding: .utf8)
    }

    static func save(_ key: String) {
        delete()
        var add = base
        add[kSecAttrAccessible as String] = kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly
        add[kSecValueData as String] = Data(key.utf8)
        SecItemAdd(add as CFDictionary, nil)
    }

    static func delete() {
        SecItemDelete(base as CFDictionary)
    }
}

/// Plays a reply through ElevenLabs: fetches chunk n+1 while chunk n plays.
@MainActor
final class ElevenLabsPlayer: NSObject, AVAudioPlayerDelegate {
    private var task: Task<Void, Never>?
    private var player: AVAudioPlayer?
    private var finished: CheckedContinuation<Void, Never>?

    /// Plays `chunks`; calls `failed` (and stops) if a chunk can't be fetched.
    func play(_ chunks: [String], voice: String, key: String,
              failed: @escaping @MainActor (Error, _ unread: [String]) -> Void,
              done: @escaping @MainActor () -> Void) {
        stop()
        task = Task { [weak self] in
            var next: Task<Data, Error>? = Self.fetch(chunks, 0, voice: voice, key: key)
            for i in chunks.indices {
                guard let self, !Task.isCancelled, let current = next else { return }
                let audio: Data
                do {
                    audio = try await current.value
                } catch {
                    if !Task.isCancelled { failed(error, Array(chunks[i...])) }
                    return
                }
                next = i + 1 < chunks.count ? Self.fetch(chunks, i + 1, voice: voice, key: key) : nil
                if Task.isCancelled { next?.cancel(); return }
                await self.playOne(audio)
            }
            if !Task.isCancelled { done() }
        }
    }

    private static func fetch(_ chunks: [String], _ i: Int, voice: String, key: String) -> Task<Data, Error> {
        Task {
            try await ElevenLabs.speech(chunks[i], voice: voice,
                                        previous: i > 0 ? chunks[i - 1] : nil,
                                        next: i + 1 < chunks.count ? chunks[i + 1] : nil,
                                        key: key)
        }
    }

    private func playOne(_ audio: Data) async {
        guard let p = try? AVAudioPlayer(data: audio) else { return }
        p.delegate = self
        player = p
        await withCheckedContinuation { c in
            finished = c
            if !p.play() { resume() }
        }
    }

    private func resume() {
        let c = finished
        finished = nil
        c?.resume()
    }

    func stop() {
        task?.cancel()
        task = nil
        player?.stop()
        player = nil
        resume()
    }

    nonisolated func audioPlayerDidFinishPlaying(_ p: AVAudioPlayer, successfully: Bool) {
        Task { @MainActor in self.resume() }
    }

    nonisolated func audioPlayerDecodeErrorDidOccur(_ p: AVAudioPlayer, error: Error?) {
        Task { @MainActor in self.resume() }
    }
}
