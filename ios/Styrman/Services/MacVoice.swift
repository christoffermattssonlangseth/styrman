// Read-aloud with natural voices made on the paired Mac (Kokoro-82M, open source,
// through `styr voice setup`). The phone sends the reply's text over its usual
// connection and plays the audio that comes back. Without it (not set up, Mac out
// of reach, a language Kokoro doesn't speak) the phone reads with its own voices.

import AVFoundation
import Foundation
import NaturalLanguage

enum MacVoice {
    struct Voice: Decodable, Hashable, Identifiable, Sendable {
        let id: String
        let name: String
        let accent: String
        let female: Bool
        var label: String { "\(name) · \(accent)" }
    }

    struct Status: Decodable, Sendable {
        let ready: Bool
        let voices: [Voice]
    }

    /// The first chunk is short so reading starts quickly; later ones are made while
    /// the one before plays.
    static let firstChunk = 250
    static let chunkLimit = 1_000

    // MARK: Settings

    /// Use the Mac's voices when it has them (on unless turned off).
    static var on: Bool {
        get { UserDefaults.standard.object(forKey: "voice.mac") as? Bool ?? true }
        set { UserDefaults.standard.set(newValue, forKey: "voice.mac") }
    }

    static let defaults: [AgentKind: String] = [.claude: "af_heart", .codex: "am_michael", .antigravity: "bf_emma"]

    static func key(_ agent: AgentKind) -> String { "voice.mac.\(agent.rawValue)" }
    static func chosen(_ agent: AgentKind) -> String? { UserDefaults.standard.string(forKey: key(agent)) }
    static func choose(_ id: String?, for agent: AgentKind) { UserDefaults.standard.set(id, forKey: key(agent)) }
    static func voice(for agent: AgentKind) -> String { chosen(agent) ?? defaults[agent] ?? "af_heart" }

    /// Kokoro reads English; anything else stays with the phone's voices.
    static func readsLanguage(of text: String) -> Bool {
        let r = NLLanguageRecognizer()
        r.processString(String(text.prefix(1_000)))
        guard let lang = r.dominantLanguage else { return true }
        return lang == .english
    }

    /// Paragraphs joined into chunks of at most `limit` characters (a longer
    /// paragraph is split at sentence ends): few requests, and the first comes back fast.
    static func chunks(_ paragraphs: [String], first: Int = firstChunk, limit: Int = chunkLimit) -> [String] {
        var out: [String] = []
        var current = ""
        func flush() { if !current.isEmpty { out.append(current); current = "" } }
        for p in paragraphs {
            // Long paragraphs in sentence runs no longer than the first chunk, so any
            // of them can start reading; runs of one paragraph are joined by a space,
            // paragraphs by a line break (a pause).
            for (i, piece) in (p.count <= first ? [p] : sentences(p, limit: first)).enumerated() {
                let cap = out.isEmpty ? first : limit
                if !current.isEmpty, current.count + piece.count + 1 > cap { flush() }
                current += current.isEmpty ? piece : (i == 0 ? "\n" : " ") + piece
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
            let t = s.trimmingCharacters(in: .whitespaces)
            if !current.isEmpty, current.count + t.count + 1 > limit { out.append(current); current = "" }
            current += current.isEmpty ? t : " " + t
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

/// Plays a reply chunk by chunk: fetches chunk n+1 while chunk n plays.
@MainActor
final class ChunkPlayer: NSObject, AVAudioPlayerDelegate {
    typealias Fetch = @MainActor (_ text: String, _ first: Bool) async throws -> Data

    private var task: Task<Void, Never>?
    private var player: AVAudioPlayer?
    private var finished: CheckedContinuation<Void, Never>?

    /// Plays `chunks`; calls `failed` with what's still unread (and stops) if a chunk can't be fetched.
    func play(_ chunks: [String], fetch: @escaping Fetch,
              failed: @escaping @MainActor (Error, _ unread: [String]) -> Void,
              done: @escaping @MainActor () -> Void) {
        stop()
        task = Task { [weak self] in
            var next: Task<Data, Error>? = Task { try await fetch(chunks[0], true) }
            for i in chunks.indices {
                guard let self, !Task.isCancelled, let current = next else { return }
                let audio: Data
                do {
                    audio = try await current.value
                } catch {
                    if !Task.isCancelled { failed(error, Array(chunks[i...])) }
                    return
                }
                next = i + 1 < chunks.count ? Task { try await fetch(chunks[i + 1], false) } : nil
                if Task.isCancelled { next?.cancel(); return }
                await self.playOne(audio)
            }
            if !Task.isCancelled { done() }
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
