// Walk mode: steer one session with AirPods in, phone in hand or pocket. When the
// agent's turn ends its reply is read aloud, then dictation starts into the message
// box; a pause of a couple of seconds sends what you said. Approvals are read out
// but never answered by voice: approving stays a tap on the screen.
//
// WalkLoop decides what happens (and is tested); WalkMode carries it out with the
// app's Speaker and Dictation; the message box does the sending (see Composer).

import AVFoundation
import AudioToolbox
import Foundation
import Observation
import UIKit

/// The walk-mode loop as a plain state machine: idle → reading → listening → sending.
/// Events come in with the time they happened; what to do comes back as effects.
struct WalkLoop: Equatable {
    enum Phase: Equatable { case idle, reading, listening, sending }
    enum Cue: Equatable { case listening, sent, cancelled }
    enum Effect: Equatable {
        /// Read this aloud (a reply, an approval, a word of feedback).
        case speak(String)
        case stopSpeaking
        /// Start dictation into the message box.
        case listen
        /// Stop dictation; what's in the box stays.
        case stopListening
        /// Send what's in the box.
        case send
        /// Take what dictation wrote back out of the box.
        case discard
        case cue(Cue)
    }

    /// No new words for this long ends what you're saying.
    static let silence: TimeInterval = 2
    /// Listening with nothing said for this long gives up (the mic isn't left on).
    static let noSpeech: TimeInterval = 30

    private(set) var phase: Phase = .idle
    /// Listen when the reading ends (not after an approval: that's answered on screen).
    private var listensAfter = false
    private(set) var words = ""
    private var lastWordsAt: Date?
    private var listeningSince: Date?

    /// The agent finished its turn: read the reply, then listen.
    mutating func turnEnded(reply: String) -> [Effect] {
        let out = leaveCurrent()
        phase = .reading
        listensAfter = true
        return out + [.speak(reply)]
    }

    /// The agent asks for approval: read it out, then wait for a tap. Whatever was
    /// being dictated stays in the box, unsent.
    mutating func approvalNeeded(_ spoken: String) -> [Effect] {
        let out = leaveCurrent()
        phase = .reading
        listensAfter = false
        return out + [.speak(spoken)]
    }

    mutating func readingEnded(at now: Date) -> [Effect] {
        guard phase == .reading else { return [] }
        guard listensAfter else {
            phase = .idle
            return []
        }
        phase = .listening
        words = ""
        lastWordsAt = nil
        listeningSince = now
        return [.cue(.listening), .listen]
    }

    /// The dictation's transcript so far.
    mutating func heard(_ transcript: String, at now: Date) {
        guard phase == .listening else { return }
        let t = transcript.trimmingCharacters(in: .whitespacesAndNewlines)
        guard t != words else { return }
        words = t
        lastWordsAt = now
    }

    /// Time passes: a pause after words ends them; a long silence gives up.
    mutating func tick(at now: Date) -> [Effect] {
        guard phase == .listening else { return [] }
        if let last = lastWordsAt, !words.isEmpty {
            return now.timeIntervalSince(last) >= Self.silence ? finished(at: now) : []
        }
        if let since = listeningSince, now.timeIntervalSince(since) >= Self.noSpeech {
            phase = .idle
            return [.stopListening, .cue(.cancelled)]
        }
        return []
    }

    /// Dictation stopped by itself (recognition ended, or it couldn't start).
    mutating func listeningEnded(at now: Date) -> [Effect] {
        guard phase == .listening else { return [] }
        guard !words.isEmpty else {
            phase = .idle
            return []
        }
        return finished(at: now)
    }

    /// You tapped the box or the dictation button: it's yours to finish by hand.
    mutating func takeOver() -> [Effect] {
        let out = leaveCurrent()
        phase = .idle
        return out
    }

    /// The box was sent (by walk mode or by hand).
    mutating func sent() {
        if phase == .listening || phase == .sending { phase = .idle }
    }

    /// The agent started working (say, on a message typed at the Mac): stop
    /// listening if nothing was said yet.
    mutating func agentStarted() -> [Effect] {
        guard phase == .listening, words.isEmpty else { return [] }
        phase = .idle
        return [.stopListening]
    }

    /// Walk mode off, or the session left.
    mutating func stop() -> [Effect] {
        let out = leaveCurrent()
        phase = .idle
        return out
    }

    private mutating func leaveCurrent() -> [Effect] {
        switch phase {
        case .reading: return [.stopSpeaking]
        case .listening: return [.stopListening]
        case .idle, .sending: return []
        }
    }

    /// You stopped speaking: send it, or on "cancel" drop it and listen again.
    private mutating func finished(at now: Date) -> [Effect] {
        if Self.isCancel(words) {
            phase = .reading
            listensAfter = true
            return [.stopListening, .discard, .cue(.cancelled), .speak("Cancelled.")]
        }
        phase = .sending
        return [.stopListening, .cue(.sent), .send]
    }

    /// "Cancel" said on its own (not a message that happens to contain it).
    static func isCancel(_ said: String) -> Bool {
        let plain = said.lowercased()
            .components(separatedBy: CharacterSet.letters.union(.whitespaces).inverted).joined()
            .split(separator: " ").joined(separator: " ")
        return ["cancel", "cancel that", "cancel it", "cancel this", "cancel message", "cancel the message",
                "never mind", "nevermind", "forget it", "scratch that", "avbryt"].contains(plain)
    }

    /// What's read out for a request on screen: what the agent wants, and that the
    /// answer is a tap (never by voice).
    static func approvalText(agent: String, tool: ToolKind, title: String,
                             question: String? = nil, inTerminal: Bool = false) -> String {
        if inTerminal { return "\(agent) is waiting for you in the terminal. Answer it on the screen." }
        if let question { return "\(agent) asks: \(question) Answer it on the screen." }
        // A long script read out in full is no use on a walk: the start says what it is.
        let title = title.count > 160 ? String(title.prefix(160)) + ", and more" : title
        let what = tool == .execute ? "wants to run: \(title)." : "needs your approval: \(title)."
        return "\(agent) \(what) Approve it on the screen."
    }
}

/// Whether sound goes to headphones (AirPods and other Bluetooth, or wired). Walk
/// mode only talks and listens through them: never out loud from the speaker.
enum Headphones {
    static let ports: Set<AVAudioSession.Port> = [.bluetoothA2DP, .bluetoothHFP, .bluetoothLE, .headphones]

    static func among(_ outputs: [AVAudioSession.Port]) -> Bool { outputs.contains(where: ports.contains) }

    static var connected: Bool {
        among(AVAudioSession.sharedInstance().currentRoute.outputs.map(\.portType))
    }
}

/// Runs the walk loop for the open session: reads with `Speaker`, listens with the
/// message box's `Dictation`, and asks the box to send or discard.
@MainActor @Observable
final class WalkMode {
    /// Something the message box does for walk mode (it owns the text).
    struct BoxRequest: Equatable {
        enum Action: Equatable { case listen, send, discard }
        let id: Int
        let action: Action
    }

    private(set) var isOn = false
    private(set) var loop = WalkLoop()
    private(set) var request: BoxRequest?
    /// Headphones in: walk mode reads and listens only then.
    private(set) var headphones = Headphones.connected
    /// The message box's dictation (walk mode and the mic button share it).
    let dictation = Dictation()

    var phase: WalkLoop.Phase { loop.phase }

    private let speaker = Speaker.shared
    private var agent: AgentKind = .unknown
    /// What's being read for walk mode (Speaker's id for it).
    private var readingId: String?
    /// The id the next reading goes by (a reply's own, so its play button shows it).
    private var nextReadingId: String?
    /// The reply last read, so one reply is read once.
    private var lastReplyId: String?
    /// Dictation has started since walk mode asked for it: only then is its
    /// transcript this message's (before, it's the last one's).
    private var dictationStarted = false
    private var ticker: Task<Void, Never>?
    private var routes: Task<Void, Never>?
    private var requests = 0
    private var readings = 0

    func turnOn(agent: AgentKind) {
        guard !isOn else { return }
        isOn = true
        self.agent = agent
        // Hands-free means the screen mustn't lock under you (the app would stop).
        UIApplication.shared.isIdleTimerDisabled = true
        headphones = Headphones.connected
        routes = Task { @MainActor [weak self] in
            for await _ in NotificationCenter.default.notifications(named: AVAudioSession.routeChangeNotification) {
                self?.routeChanged()
            }
        }
        ticker = Task { @MainActor [weak self] in
            while !Task.isCancelled {
                try? await Task.sleep(for: .milliseconds(250))
                self?.step()
            }
        }
    }

    func turnOff() {
        guard isOn else { return }
        run(loop.stop())
        isOn = false
        ticker?.cancel()
        ticker = nil
        routes?.cancel()
        routes = nil
        readingId = nil
        lastReplyId = nil
        UIApplication.shared.isIdleTimerDisabled = false
    }

    /// The turn ended with this reply (each reply is read once).
    func turnEnded(replyId: String, text: String) {
        guard isOn, replyId != lastReplyId else { return }
        lastReplyId = replyId
        guard headphones else { return }
        // Dictating by hand: don't talk over you.
        if loop.phase == .idle, dictation.isListening { return }
        nextReadingId = replyId
        run(loop.turnEnded(reply: text))
    }

    func approvalNeeded(request: String, spoken: String) {
        guard isOn, headphones else { return }
        nextReadingId = "walk-approval-\(request)"
        run(loop.approvalNeeded(spoken))
    }

    func agentStarted() { if isOn { run(loop.agentStarted()) } }

    /// You tapped into the box or the dictation button.
    func takeOver() { if isOn { run(loop.takeOver()) } }

    /// The box sent its message (walk mode's or yours).
    func boxSent() { loop.sent() }

    /// Headphones taken out: stop at once (nothing goes to the speaker). Put back
    /// in: the next reply is read.
    private func routeChanged() {
        let now = Headphones.connected
        guard now != headphones else { return }
        headphones = now
        if !now { run(loop.stop()) }
    }

    private func step() {
        let now = Date()
        switch loop.phase {
        case .reading:
            // Done, stopped by hand, or never started (nothing to read).
            if speaker.speakingId != readingId { run(loop.readingEnded(at: now)) }
        case .listening:
            if dictation.isListening { dictationStarted = true }
            if dictation.state == .denied || dictation.state == .unavailable {
                return run(loop.listeningEnded(at: now))
            }
            guard dictationStarted else { return run(loop.tick(at: now)) }
            loop.heard(dictation.transcript, at: now)
            if !dictation.isListening {
                run(loop.listeningEnded(at: now))
            } else {
                run(loop.tick(at: now))
            }
        case .idle, .sending:
            break
        }
    }

    private func run(_ effects: [WalkLoop.Effect]) {
        for effect in effects {
            switch effect {
            case .speak(let text):
                readings += 1
                let id = nextReadingId ?? "walk-\(readings)"
                nextReadingId = nil
                readingId = id
                speaker.speak(text, id: id, agent: agent)
            case .stopSpeaking:
                speaker.stop()
            case .listen:
                dictationStarted = false
                ask(.listen)
            case .stopListening:
                dictation.stop()
            case .send:
                ask(.send)
            case .discard:
                ask(.discard)
            case .cue(let cue):
                play(cue)
            }
        }
    }

    private func ask(_ action: BoxRequest.Action) {
        requests += 1
        request = BoxRequest(id: requests, action: action)
    }

    /// A short sound and a tap on the wrist (or in the pocket): your turn, sent, dropped.
    private func play(_ cue: WalkLoop.Cue) {
        switch cue {
        case .listening:
            AudioServicesPlaySystemSound(1113)
            UIImpactFeedbackGenerator(style: .light).impactOccurred()
        case .sent:
            AudioServicesPlaySystemSound(1004)
            UINotificationFeedbackGenerator().notificationOccurred(.success)
        case .cancelled:
            AudioServicesPlaySystemSound(1114)
            UINotificationFeedbackGenerator().notificationOccurred(.warning)
        }
    }
}
