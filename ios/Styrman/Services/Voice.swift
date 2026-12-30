import AVFoundation
import Observation
import os
import Speech
import UIKit

// Voice, both ways, entirely on the phone:
// - Dictation: speech → text in the message box (Apple's speech recognizer, kept on
//   the device when the device supports it, so prompts about your code stay local).
// - Read aloud: replies → speech, with a different voice per agent: natural voices
//   made on the paired Mac when it has them (see MacVoice), else AVSpeechSynthesizer.

/// Dictation into the message box.
@MainActor @Observable
final class Dictation {
    enum State: Equatable { case idle, starting, listening, denied, unavailable }

    private(set) var state: State = .idle {
        didSet { Self.track(self) }
    }
    /// Live transcript of the current dictation.
    private(set) var transcript = ""
    /// The recognizer's final answer, once it has given one without an error. Only
    /// this counts as having heard a whole phrase (not the partial text, not what
    /// was heard before an error).
    private(set) var finalTranscript: String?
    /// The last dictation ended with an error.
    private(set) var failed = false

    /// Dictations listening right now, app-wide: one microphone, one owner.
    private static var active: Set<ObjectIdentifier> = []
    private static func track(_ d: Dictation) {
        if d.isListening { active.insert(ObjectIdentifier(d)) } else { active.remove(ObjectIdentifier(d)) }
    }
    /// Another dictation (the message box's mic) has the microphone.
    static func othersListening(besides d: Dictation) -> Bool {
        !active.subtracting([ObjectIdentifier(d)]).isEmpty
    }

    /// Forget what was heard (a phrase that was handled).
    func discardHeard() {
        transcript = ""
        finalTranscript = nil
        failed = false
    }

    private let engine = AVAudioEngine()
    private var request: SFSpeechAudioBufferRecognitionRequest?
    private var task: SFSpeechRecognitionTask?
    private var recognizer: SFSpeechRecognizer?
    /// Which dictation is current. A stopped one still reports for a moment (its
    /// final words, then its end): once a new one has started, that's ignored.
    private var generation = 0

    var isListening: Bool { state == .listening || state == .starting }

    func toggle() async {
        if isListening { stop() } else { await start() }
    }

    func start(walkMode: Bool = false) async {
        guard !isListening else { return }
        state = .starting
        transcript = ""
        finalTranscript = nil
        failed = false
        generation += 1
        let current = generation
        let authorized = await Self.authorized()
        guard generation == current else { return }
        guard authorized else {
            state = .denied
            return
        }
        guard let recognizer = SFSpeechRecognizer(locale: .current) ?? SFSpeechRecognizer(locale: Locale(identifier: "en-US")),
              recognizer.isAvailable
        else {
            state = .unavailable
            return
        }
        // Walk mode never starts its recorder while another dictation has the microphone.
        if walkMode, Self.othersListening(besides: self) {
            state = .idle
            return
        }
        self.recognizer = recognizer
        Speaker.shared.stop()  // don't transcribe our own read-aloud
        do {
            let session = AVAudioSession.sharedInstance()
            try session.setCategory(.playAndRecord, mode: .measurement, options: [.duckOthers, .defaultToSpeaker, .allowBluetoothHFP])
            // Walk mode's cues (a sound, a tap) play as listening starts.
            try? session.setAllowHapticsAndSystemSoundsDuringRecording(true)
            try session.setActive(true, options: .notifyOthersOnDeactivation)

            if walkMode, !Headphones.connected {
                finish()
                state = .unavailable
                return
            }
            let request = SFSpeechAudioBufferRecognitionRequest()
            request.shouldReportPartialResults = true
            request.addsPunctuation = true
            if recognizer.supportsOnDeviceRecognition { request.requiresOnDeviceRecognition = true }
            self.request = request

            let input = engine.inputNode
            let format = input.outputFormat(forBus: 0)
            input.removeTap(onBus: 0)
            // The tap runs on an audio thread: it only hands buffers to the request.
            input.installTap(onBus: 0, bufferSize: 1024, format: format, block: Self.tap(feeding: request))
            engine.prepare()
            try engine.start()

            task = recognizer.recognitionTask(
                with: request,
                resultHandler: Self.detailedResults { [weak self] text, isFinal, failed in
                    Task { @MainActor in
                        guard let self, self.generation == current else { return }
                        if let text { self.transcript = text }
                        if failed { self.failed = true }
                        else if isFinal { self.finalTranscript = text ?? self.transcript }
                        if isFinal || failed { self.finish() }
                    }
                })
            state = .listening
        } catch {
            finish()
            state = .unavailable
        }
    }

    /// Stop listening; the transcript so far stays.
    /// `releaseAudio: false` when something else has taken the audio session over (the
    /// message box's microphone): it must not be deactivated under it.
    func stop(releaseAudio: Bool = true) {
        guard isListening else { return }
        if state == .starting { generation += 1 }
        request?.endAudio()
        finish(releaseAudio: releaseAudio)
    }

    private func finish(releaseAudio: Bool = true) {
        if engine.isRunning { engine.stop() }
        engine.inputNode.removeTap(onBus: 0)
        task?.cancel()
        task = nil
        request = nil
        if state == .listening || state == .starting { state = .idle }
        if releaseAudio { try? AVAudioSession.sharedInstance().setActive(false, options: .notifyOthersOnDeactivation) }
    }

    // The callbacks below are called by iOS on its own threads. They're made here,
    // outside the main actor: a closure written inside a @MainActor method is
    // assumed to run on the main thread, and Swift stops the app when it doesn't.

    nonisolated static func tap(feeding request: SFSpeechAudioBufferRecognitionRequest) -> AVAudioNodeTapBlock {
        nonisolated(unsafe) let request = request
        return { buffer, _ in request.append(buffer) }
    }

    nonisolated static func results(
        _ handle: @escaping @Sendable (_ text: String?, _ ended: Bool) -> Void
    ) -> @Sendable (SFSpeechRecognitionResult?, (any Error)?) -> Void {
        { result, error in
            handle(result?.bestTranscription.formattedString, (result?.isFinal ?? false) || error != nil)
        }
    }

    /// Like `results`, but says whether it was the final answer and whether it failed.
    nonisolated static func detailedResults(
        _ handle: @escaping @Sendable (_ text: String?, _ isFinal: Bool, _ failed: Bool) -> Void
    ) -> @Sendable (SFSpeechRecognitionResult?, (any Error)?) -> Void {
        { result, error in
            handle(result?.bestTranscription.formattedString, result?.isFinal ?? false, error != nil)
        }
    }

    /// How the speech permission is asked for (tests replace it to answer from another thread).
    typealias AuthRequester = @Sendable (@escaping @Sendable (SFSpeechRecognizerAuthorizationStatus) -> Void) -> Void

    nonisolated static let systemAuth: AuthRequester = { reply in
        SFSpeechRecognizer.requestAuthorization(reply)
    }

    /// The handler iOS calls with the answer, on one of its own threads. Built in a
    /// synchronous nonisolated function so it carries no actor isolation at all.
    nonisolated static func authReply(_ done: @escaping @Sendable (Bool) -> Void)
        -> @Sendable (SFSpeechRecognizerAuthorizationStatus) -> Void
    {
        { status in done(status == .authorized) }
    }

    nonisolated static func speechAuthorized(using request: AuthRequester = systemAuth) async -> Bool {
        await withCheckedContinuation { (c: CheckedContinuation<Bool, Never>) in
            request(authReply { c.resume(returning: $0) })
        }
    }

    nonisolated static func authorized() async -> Bool {
        guard await speechAuthorized() else { return false }
        return await AVAudioApplication.requestRecordPermission()
    }
}

/// Which utterances belong to the reading in progress, and whether any was cut off.
struct UtteranceTracker: Equatable {
    private(set) var live: Set<ObjectIdentifier> = []
    private(set) var cutOff = false

    mutating func reset() { live = []; cutOff = false }
    mutating func add(_ id: ObjectIdentifier) { live.insert(id) }

    /// An utterance ended. False when it is not part of the reading (a stale callback).
    mutating func ended(_ id: ObjectIdentifier, completed: Bool) -> Bool {
        guard live.remove(id) != nil else { return false }
        if !completed { cutOff = true }
        return true
    }
}

/// Reads replies aloud, each agent in its own voice.
@MainActor @Observable
final class Speaker: NSObject, AVSpeechSynthesizerDelegate {
    static let shared = Speaker()

    /// The id of the message being read, if any.
    private(set) var speakingId: String?
    private(set) var finishedVerbatimId: String?
    /// The reading that was read to its end (not cut off by another reading, a stop
    /// or dictation).
    private(set) var finishedId: String?
    /// The utterances of the current reading: a late callback from an old one is not this one's.
    private var tracker = UtteranceTracker()
    private var verbatimUtterance: ObjectIdentifier?

    /// Read new replies aloud while a session is open.
    var autoRead: Bool = UserDefaults.standard.bool(forKey: "voice.autoRead") {
        didSet { UserDefaults.standard.set(autoRead, forKey: "voice.autoRead") }
    }

    private let synth = AVSpeechSynthesizer()
    private let chunkPlayer = ChunkPlayer()
    /// Where the Mac's voices come from (set by the app).
    weak var connection: DaemonConnection?
    /// What the Mac said about its voices, once asked (nil: not asked, or unreachable).
    private(set) var macStatus: MacVoice.Status?
    /// Why the Mac's voice last failed (shown in settings); the phone's voice read instead.
    private(set) var macError: String?

    /// Whether replies are read with the Mac's voices.
    var usesMac: Bool { MacVoice.on && macStatus?.ready == true }

    override init() {
        super.init()
        synth.delegate = self
    }

    func toggle(_ text: String, id: String, agent: AgentKind) {
        if speakingId == id { stop() } else { speak(text, id: id, agent: agent) }
    }

    /// Utterances of the current reply still to finish.
    private var remaining = 0

    /// `quiet`: for text that must stay on the phone and obey the silent switch (Inbox
    /// walk mode): never the Mac's voices, and an ambient session, which the silent
    /// switch mutes like the app's other sounds.
    func speak(_ text: String, id: String, agent: AgentKind, verbatimOnPhone: Bool = false, headphonesOnly: Bool = false,
               quiet: Bool = false) {
        let parts = verbatimOnPhone ? [text] : SpeechText.paragraphs(SpeechText.clean(text))
        guard !parts.isEmpty else { return }
        stop()
        tracker.reset()
        finishedId = nil
        if quiet {
            try? AVAudioSession.sharedInstance().setCategory(.ambient, mode: .default, options: [])
        } else {
            try? AVAudioSession.sharedInstance().setCategory(.playback, mode: .spokenAudio, options: [.duckOthers])
        }
        try? AVAudioSession.sharedInstance().setActive(true)
        if headphonesOnly, !Headphones.connected {
            releaseAudioSoon()
            return
        }
        speakingId = id
        if !verbatimOnPhone, !quiet, usesMac, let connection, connection.state == .connected, MacVoice.readsLanguage(of: text) {
            speakOnMac(MacVoice.chunks(parts), id: id, agent: agent, connection: connection)
        } else {
            speakOnPhone(parts, agent: agent, verbatim: verbatimOnPhone)
        }
    }

    /// Ask the Mac whether it has voices (and wake them, so the next reply starts quickly).
    func refreshMac() async {
        guard let connection, connection.state == .connected else { return }
        if let status = try? await connection.speechStatus() { macStatus = status }
    }

    private func speakOnMac(_ chunks: [String], id: String, agent: AgentKind, connection: DaemonConnection) {
        let voice = MacVoice.voice(for: agent)
        chunkPlayer.play(chunks, fetch: { [weak connection] text, first in
            guard let connection else { throw CancellationError() }
            // Waiting long for the first words is worse than the phone's own voice.
            return try await connection.speech(text, voice: voice, timeout: first ? 15 : 60)
        }, failed: { [weak self] error, unread in
            guard let self, self.speakingId == id else { return }
            self.macError = error.localizedDescription
            self.speakOnPhone(unread.flatMap(SpeechText.paragraphs), agent: agent)
        }, done: { [weak self] in
            guard let self, self.speakingId == id else { return }
            self.macError = nil
            self.remaining = 1
            self.done()
        })
    }

    private func speakOnPhone(_ parts: [String], agent: AgentKind, verbatim: Bool = false) {
        let voice = VoiceChoice.voice(for: agent)
        remaining = parts.count
        // One utterance per paragraph or list item, with a short breath between them:
        // closer to how a person reads than one long run.
        for (i, part) in parts.enumerated() {
            let u = AVSpeechUtterance(string: part)
            u.voice = voice
            u.rate = VoiceChoice.rate
            u.pitchMultiplier = 1.0
            u.postUtteranceDelay = i == parts.count - 1 ? 0 : 0.3
            if verbatim { verbatimUtterance = ObjectIdentifier(u) }
            tracker.add(ObjectIdentifier(u))
            synth.speak(u)
        }
    }

    /// Hear what an agent sounds like (settings).
    func preview(_ agent: AgentKind) {
        speak("Hi, this is \(agent.displayName). I'll read my replies to you like this.", id: "preview-\(agent.rawValue)", agent: agent)
    }

    func stop() {
        remaining = 0
        tracker.reset()
        verbatimUtterance = nil
        finishedVerbatimId = nil
        chunkPlayer.stop()
        if synth.isSpeaking { synth.stopSpeaking(at: .immediate) }
        if speakingId != nil { releaseAudioSoon() }
        speakingId = nil
    }

    nonisolated func speechSynthesizer(_ s: AVSpeechSynthesizer, didFinish u: AVSpeechUtterance) {
        let id = ObjectIdentifier(u)
        Task { @MainActor in self.phoneSpeechEnded(id, completed: true) }
    }

    nonisolated func speechSynthesizer(_ s: AVSpeechSynthesizer, didCancel u: AVSpeechUtterance) {
        let id = ObjectIdentifier(u)
        Task { @MainActor in self.phoneSpeechEnded(id, completed: false) }
    }

    private func phoneSpeechEnded(_ id: ObjectIdentifier, completed: Bool) {
        // A late callback from an utterance that was stopped or replaced counts for nothing.
        guard tracker.ended(id, completed: completed) else { return }
        if let verbatimUtterance {
            guard id == verbatimUtterance else { return }
            if completed { finishedVerbatimId = speakingId }
            self.verbatimUtterance = nil
        }
        done()
    }

    private func done() {
        remaining = max(0, remaining - 1)
        guard remaining == 0 else { return }
        if !tracker.cutOff, let speakingId { finishedId = speakingId }
        speakingId = nil
        releaseAudioSoon()
    }

    /// Let the voice's last samples play out before letting go of the audio (and
    /// un-ducking other apps): deactivating right away cuts them off with a click.
    private func releaseAudioSoon() {
        Task { @MainActor [weak self] in
            try? await Task.sleep(for: .milliseconds(500))
            guard let self, self.speakingId == nil, !self.synth.isSpeaking else { return }
            // Dictation took the audio over meanwhile (walk mode listens right after
            // reading): letting go now would cut its microphone off.
            guard AVAudioSession.sharedInstance().category != .playAndRecord else { return }
            try? AVAudioSession.sharedInstance().setActive(false, options: .notifyOthersOnDeactivation)
        }
    }
}

/// A list that is slow to make, made once and kept until forgotten or asked for under
/// another key.
final class KeptList<Element>: Sendable {
    private let kept = OSAllocatedUnfairLock<(key: String, items: [Element])?>(uncheckedState: nil)
    private let load: @Sendable () -> [Element]

    init(load: @escaping @Sendable () -> [Element]) {
        self.load = load
    }

    func items(for key: String) -> [Element] {
        kept.withLockUnchecked { kept in
            if let kept, kept.key == key { return kept.items }
            let items = load()
            kept = (key, items)
            return items
        }
    }

    func forget() {
        kept.withLockUnchecked { $0 = nil }
    }
}

/// Which voice each agent speaks with. By default each agent gets a different one of
/// the best voices installed for the phone's language, plus a slightly different
/// pitch, so they're distinct even with a single voice. Settings can override it.
enum VoiceChoice {
    static let agents: [AgentKind] = [.claude, .codex, .antigravity]

    /// A touch calmer than the default rate, at each voice's own pitch: pitch-shifting
    /// a voice is what makes it sound synthetic.
    static let rate: Float = AVSpeechUtteranceDefaultSpeechRate * 0.96

    /// Whether a Premium voice is installed for this language (they sound best).
    static var hasPremiumVoice: Bool {
        available().contains { $0.quality == .premium }
    }

    /// Voices for the phone's language, best quality first. Kept: listing the installed
    /// voices takes tens of milliseconds, and Settings asks several times per redraw.
    static func available() -> [AVSpeechSynthesisVoice] {
        installed.items(for: Locale.current.identifier)
    }

    /// List the voices again next time (one may have been downloaded).
    static func forgetVoices() { installed.forget() }

    private static let installed: KeptList<AVSpeechSynthesisVoice> = {
        let kept = KeptList { listVoices() }
        // A voice downloaded or removed, or the app back from iOS Settings.
        for name in [AVSpeechSynthesizer.availableVoicesDidChangeNotification,
                     UIApplication.willEnterForegroundNotification] {
            _ = NotificationCenter.default.addObserver(forName: name, object: nil, queue: nil) { _ in kept.forget() }
        }
        return kept
    }()

    private static func listVoices() -> [AVSpeechSynthesisVoice] {
        let lang = Locale.current.language.languageCode?.identifier ?? "en"
        var voices = AVSpeechSynthesisVoice.speechVoices().filter { $0.language.hasPrefix(lang) }
        if voices.isEmpty { voices = AVSpeechSynthesisVoice.speechVoices().filter { $0.language.hasPrefix("en") } }
        // Novelty voices (Bells, Bubbles, …) are not for reading code reviews.
        voices = voices.filter { !$0.voiceTraits.contains(.isNoveltyVoice) }
        return voices.sorted {
            ($0.quality.rawValue, $0.language == Locale.current.identifier(.bcp47) ? 1 : 0, $0.name)
                > ($1.quality.rawValue, $1.language == Locale.current.identifier(.bcp47) ? 1 : 0, $1.name)
        }
    }

    static func key(_ agent: AgentKind) -> String { "voice.\(agent.rawValue)" }

    /// The chosen voice identifier for an agent (nil: automatic).
    static func chosen(_ agent: AgentKind) -> String? {
        UserDefaults.standard.string(forKey: key(agent))
    }

    static func choose(_ identifier: String?, for agent: AgentKind) {
        UserDefaults.standard.set(identifier, forKey: key(agent))
    }

    static func voice(for agent: AgentKind) -> AVSpeechSynthesisVoice? {
        if let id = chosen(agent), let v = AVSpeechSynthesisVoice(identifier: id) { return v }
        let voices = available()
        guard !voices.isEmpty else { return AVSpeechSynthesisVoice(language: Locale.current.identifier(.bcp47)) }
        // Prefer a different voice per agent; alternate genders when both exist.
        let ordered = interleavedByGender(voices)
        let index = agents.firstIndex(of: agent) ?? 0
        return ordered[index % ordered.count]
    }

    /// Best quality first; within the same quality, alternate female and male voices so
    /// the agents sound clearly different (Claude, Codex, agy, …).
    static func interleavedByGender(_ voices: [AVSpeechSynthesisVoice]) -> [AVSpeechSynthesisVoice] {
        let tiers = Dictionary(grouping: voices, by: { $0.quality.rawValue })
        var out: [AVSpeechSynthesisVoice] = []
        for q in tiers.keys.sorted(by: >) {
            let tier = tiers[q] ?? []
            let female = tier.filter { $0.gender == .female }
            let male = tier.filter { $0.gender == .male }
            var f = female.makeIterator(), m = male.makeIterator()
            for slot in 0..<max(female.count, male.count) * 2 {
                if let v = slot % 2 == 0 ? f.next() : m.next() { out.append(v) }
            }
            out.append(contentsOf: tier.filter { $0.gender == .unspecified })
        }
        return out.isEmpty ? voices : out
    }
}

/// Turn a Markdown reply into something pleasant to listen to.
enum SpeechText {
    /// Paragraphs and list items, read one after another with a short pause.
    static func paragraphs(_ text: String) -> [String] {
        text.components(separatedBy: "\n")
            .map { $0.trimmingCharacters(in: .whitespaces) }
            .filter { !$0.isEmpty }
    }

    static func clean(_ markdown: String) -> String {
        var s = markdown
        // Fenced code blocks: say that there is code rather than reading it.
        s = s.replacingOccurrences(of: "```[\\s\\S]*?```", with: " (code block) ", options: .regularExpression)
        // Links: keep the label.
        s = s.replacingOccurrences(of: "\\[([^\\]]+)\\]\\([^)]+\\)", with: "$1", options: .regularExpression)
        // Bare URLs.
        s = s.replacingOccurrences(of: "https?://\\S+", with: "a link", options: .regularExpression)
        // Inline code keeps its text.
        s = s.replacingOccurrences(of: "`([^`]*)`", with: "$1", options: .regularExpression)
        // Headings, emphasis, list bullets, table pipes, quotes.
        s = s.replacingOccurrences(of: "(?m)^\\s{0,3}#{1,6}\\s*", with: "", options: .regularExpression)
        s = s.replacingOccurrences(of: "(\\*\\*|__|\\*|_)(?=\\S)([^*_]+?)(?<=\\S)\\1", with: "$2", options: .regularExpression)
        s = s.replacingOccurrences(of: "(?m)^\\s*([-*+]|\\d+\\.)\\s+", with: "", options: .regularExpression)
        s = s.replacingOccurrences(of: "(?m)^\\s*>\\s?", with: "", options: .regularExpression)
        s = s.replacingOccurrences(of: "(?m)^\\s*\\|?[-:| ]+\\|[-:| ]*$", with: "", options: .regularExpression)
        s = s.replacingOccurrences(of: "|", with: ", ")
        // Paths: just the file name ("src/views/App.swift" → "App.swift").
        s = s.replacingOccurrences(of: "(?<![\\w.])(?:~|\\.{1,2})?(?:/?[\\w.-]+/)+([\\w.-]+)", with: "$1", options: .regularExpression)
        // Symbols people don't say.
        for (from, to) in [("->", " to "), ("=>", " to "), ("→", " to "), ("e.g.", "for example"), ("i.e.", "that is"),
                           ("&&", " and "), ("✓", ""), ("✅", ""), ("✗", ""), ("❌", ""), ("…", "...")] {
            s = s.replacingOccurrences(of: from, with: to)
        }
        s = s.replacingOccurrences(of: "[ \\t]+", with: " ", options: .regularExpression)
        s = s.replacingOccurrences(of: "\\n{2,}", with: "\n", options: .regularExpression)
        return s.trimmingCharacters(in: .whitespacesAndNewlines)
    }
}
