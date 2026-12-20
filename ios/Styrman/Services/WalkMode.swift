// Walk mode: steer one session with AirPods in, phone in hand or pocket. When the
// agent's turn ends its reply is read aloud, then dictation starts into the message
// box; a pause of a couple of seconds sends what you said. Whole-utterance
// commands are handled locally, including opt-in, one-time permission answers.
//
// WalkLoop decides what happens (and is tested); WalkMode carries it out with the
// app's Speaker and Dictation; the message box does the sending (see Composer).

import AVFoundation
import AudioToolbox
import Foundation
import Observation
import UIKit

enum WalkCommand: Equatable {
    case cancel, stop, readAgain, next, approve, deny

    static func parse(_ utterance: String) -> Self? {
        let plain = utterance.lowercased()
            .components(separatedBy: .punctuationCharacters).joined()
            .split(whereSeparator: \.isWhitespace).joined(separator: " ")
        return switch plain {
        case "cancel", "cancel that", "cancel it", "cancel this", "cancel message", "cancel the message",
             "never mind", "nevermind", "forget it", "scratch that", "avbryt": .cancel
        case "stop", "stopp": .stop
        case "read again", "repeat", "again", "läs igen", "igen": .readAgain
        case "next", "nästa": .next
        case "approve", "allow", "yes approve", "godkänn": .approve
        case "deny", "reject", "neka": .deny
        default: nil
        }
    }
}

/// The walk-mode loop as a plain state machine: idle → reading → listening → sending.
/// Events come in with the time they happened; what to do comes back as effects.
struct WalkLoop: Equatable {
    enum Phase: Equatable { case idle, reading, listening, sending }
    enum Cue: Equatable { case listening, sent, cancelled }
    struct Approval {
        let request: String
        let title: String
        let options: [PermissionOption]

        func answer(_ command: WalkCommand) -> Answer? {
            let kind: OptionKind = command == .approve ? .allowOnce : .rejectOnce
            guard let option = options.first(where: { $0.kind == kind }) else { return nil }
            return Answer(request: request, title: title, option: option)
        }
    }
    struct Answer: Equatable {
        let request: String
        let title: String
        let option: PermissionOption
        var approves: Bool { option.kind == .allowOnce }
    }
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
        case interrupt
        case readAgain
        case next
        case readBack(String)
        case listenForCancellation
        case resolve(Answer)
    }

    /// No new words for this long ends what you're saying.
    static let silence: TimeInterval = 2
    /// Listening with nothing said for this long gives up (the mic isn't left on).
    static let noSpeech: TimeInterval = 30

    private(set) var phase: Phase = .idle
    private var listensAfter = false
    /// While the agent works or a request is open, only spoken commands count:
    /// anything else heard (talk nearby, a half thought) is dropped, never sent.
    private(set) var commandsOnly = false
    private var confirmation: Answer?
    private var cancellationDeadline: Date?
    var isConfirming: Bool { confirmation != nil }
    private(set) var words = ""
    private var lastWordsAt: Date?
    private var listeningSince: Date?

    /// The agent finished its turn: read the reply, then listen.
    mutating func turnEnded(reply: String) -> [Effect] {
        let out = leaveCurrent()
        commandsOnly = false
        phase = .reading
        listensAfter = true
        return out + [.speak(reply)]
    }

    /// Whatever was being dictated stays in the box, unsent.
    mutating func approvalNeeded(_ spoken: String, listen: Bool = false) -> [Effect] {
        let out = leaveCurrent()
        commandsOnly = true
        return out + feedback(spoken, listen: listen)
    }

    mutating func feedback(_ text: String, listen: Bool = true) -> [Effect] {
        phase = .reading
        listensAfter = listen
        return [.speak(text)]
    }

    mutating func readingEnded(at now: Date, completed: Bool = true) -> [Effect] {
        guard phase == .reading else { return [] }
        if isConfirming {
            guard completed else { return abandonConfirmation() }
            beginListening(at: now)
            return [.cue(.listening), .listenForCancellation]
        }
        guard listensAfter else {
            phase = .idle
            return []
        }
        return listen(at: now)
    }

    mutating func listen(at now: Date, commandsOnly: Bool? = nil) -> [Effect] {
        if let commandsOnly { self.commandsOnly = commandsOnly }
        beginListening(at: now)
        return [.cue(.listening), .listen]
    }

    private mutating func beginListening(at now: Date) {
        phase = .listening
        words = ""
        lastWordsAt = nil
        listeningSince = now
    }

    /// Give the listener the full window once the microphone is actually ready.
    mutating func microphoneReady(at now: Date) {
        if isConfirming, cancellationDeadline == nil {
            cancellationDeadline = now.addingTimeInterval(Self.silence)
        }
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
    mutating func tick(at now: Date, approval: Approval? = nil, voiceApprovalOn: Bool = false) -> [Effect] {
        guard phase == .listening else { return [] }
        if let answer = confirmation {
            guard voiceApprovalOn, approval?.answer(answer.approves ? .approve : .deny) == answer else {
                return abandonConfirmation()
            }
            if Self.isCancel(words) { return abandonConfirmation(listen: true) }
            if let deadline = cancellationDeadline, now >= deadline {
                let out = stop()
                return out + [.resolve(answer)]
            }
        }
        if !isConfirming, let last = lastWordsAt, !words.isEmpty {
            return now.timeIntervalSince(last) >= Self.silence ? finished(approval, voiceApprovalOn: voiceApprovalOn, at: now) : []
        }
        if let since = listeningSince, now.timeIntervalSince(since) >= Self.noSpeech {
            // Listening for commands while the agent works: stop quietly.
            return stop() + (commandsOnly ? [] : [.cue(.cancelled)])
        }
        return []
    }

    /// Dictation stopped by itself (recognition ended, or it couldn't start).
    mutating func listeningEnded(at now: Date, approval: Approval? = nil, voiceApprovalOn: Bool = false) -> [Effect] {
        guard phase == .listening else { return [] }
        if isConfirming { return abandonConfirmation() }
        guard !words.isEmpty else {
            phase = .idle
            return []
        }
        return finished(approval, voiceApprovalOn: voiceApprovalOn, at: now)
    }

    /// You tapped the box or the dictation button: it's yours to finish by hand.
    mutating func takeOver() -> [Effect] {
        let out = leaveCurrent()
        phase = .idle
        return out
    }

    /// The box was sent (by walk mode or by hand).
    mutating func sent() {
        if phase == .listening || phase == .sending {
            _ = stop()
        }
    }

    /// The agent started working (say, on a message typed at the Mac): stop
    /// listening if nothing was said yet.
    mutating func agentStarted() -> [Effect] {
        guard phase == .listening, words.isEmpty || isConfirming else { return [] }
        return stop()
    }

    /// Walk mode off, or the session left.
    mutating func stop() -> [Effect] {
        let out = leaveCurrent()
        phase = .idle
        return out
    }

    private mutating func leaveCurrent() -> [Effect] {
        confirmation = nil
        cancellationDeadline = nil
        switch phase {
        case .reading: return [.stopSpeaking]
        case .listening: return [.stopListening]
        case .idle, .sending: return []
        }
    }

    private mutating func abandonConfirmation(listen: Bool = false) -> [Effect] {
        let out = stop()
        return out + [.cue(.cancelled)] + feedback("Cancelled.", listen: listen)
    }

    private mutating func finished(_ approval: Approval?, voiceApprovalOn: Bool, at now: Date) -> [Effect] {
        guard let command = WalkCommand.parse(words) else {
            if commandsOnly {
                // Not a command: drop it and keep listening for one.
                beginListening(at: now)
                return [.stopListening, .discard, .listen]
            }
            phase = .sending
            return [.stopListening, .cue(.sent), .send]
        }
        phase = .idle
        let out: [Effect] = [.stopListening, .discard]
        switch command {
        case .cancel:
            return out + [.cue(.cancelled)] + feedback("Cancelled.")
        case .stop: return out + [.interrupt]
        case .readAgain: return out + [.readAgain]
        case .next: return out + [.next]
        case .approve, .deny:
            guard voiceApprovalOn else {
                return out + feedback("Approving by voice is off in Settings.")
            }
            guard let approval else { return out + feedback("No approval can be answered by voice right now.") }
            guard let answer = approval.answer(command) else {
                return out + feedback("Use the screen to answer this request.")
            }
            confirmation = answer
            phase = .reading
            let verb = answer.approves ? "Approving" : "Denying"
            return out + [.readBack("\(verb): \(answer.title). Say cancel to stop.")]
        }
    }

    /// "Cancel" said on its own (not a message that happens to contain it).
    static func isCancel(_ said: String) -> Bool {
        WalkCommand.parse(said) == .cancel
    }

    /// What's read out for a request on screen.
    static func approvalText(agent: String, tool: ToolKind, title: String,
                             question: String? = nil, inTerminal: Bool = false,
                             voiceOptions: [String] = []) -> String {
        if inTerminal { return "\(agent) is waiting for you in the terminal. Answer it on the screen." }
        if let question { return "\(agent) asks: \(question) Answer it on the screen." }
        // A long script read out in full is no use on a walk: the start says what it is.
        let title = title.count > 160 ? String(title.prefix(160)) + ", and more" : title
        let what = tool == .execute ? "wants to run: \(title)." : "needs your approval: \(title)."
        let instruction = voiceOptions.isEmpty
            ? "Approve it on the screen."
            : "Say \(voiceOptions.joined(separator: " or ")), or answer on the screen."
        return "\(agent) \(what) \(instruction)"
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
    static let voiceApprovalKey = "walkVoiceApproval"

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
    private weak var connection: DaemonConnection?
    private weak var machines: Machines?
    private var session: String?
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

    func turnOn(agent: AgentKind, connection: DaemonConnection, machines: Machines, session: String) {
        guard !isOn else { return }
        // One walk mode at a time: this turns the Inbox's off.
        WalkExclusive.claim(self) { [weak self] in self?.turnOff() }
        isOn = true
        self.agent = agent
        self.connection = connection
        self.machines = machines
        self.session = session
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
                do { try await Task.sleep(for: .milliseconds(250)) } catch { break }
                self?.step()
            }
        }
    }

    func turnOff() {
        guard isOn else { return }
        WalkExclusive.release(self)
        run(loop.stop())
        isOn = false
        ticker?.cancel()
        ticker = nil
        routes?.cancel()
        routes = nil
        readingId = nil
        lastReplyId = nil
        session = nil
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

    func approvalNeeded(_ item: PermissionItem, summary: SessionSummary) {
        guard isOn, headphones else { return }
        var voiceOptions: [String] = []
        if voiceApprovalOn, let approval = currentApproval, approval.request == item.request {
            if approval.answer(.approve) != nil { voiceOptions.append("approve") }
            if approval.answer(.deny) != nil { voiceOptions.append("deny") }
        }
        let spoken = WalkLoop.approvalText(agent: summary.agent.displayName, tool: item.tool.kind,
                                           title: displayTitle(item.tool, cwd: summary.cwd),
                                           question: item.isQuestion ? AgentQuestion.all(in: item.tool.input).first?.question : nil,
                                           inTerminal: item.isTerminalWait, voiceOptions: voiceOptions)
        nextReadingId = "walk-approval-\(item.request)"
        run(loop.approvalNeeded(spoken, listen: summary.acceptsPrompts))
    }

    func beginListening() {
        guard isOn, headphones, loop.phase == .idle, !dictation.isListening else { return }
        // Not after a reply (that listen comes from turnEnded): commands only.
        run(loop.listen(at: Date(), commandsOnly: true))
    }

    func agentStarted() {
        guard isOn else { return }
        if loop.phase == .idle { beginListening() }
        else { run(loop.agentStarted()) }
    }

    private var voiceApprovalOn: Bool { UserDefaults.standard.bool(forKey: Self.voiceApprovalKey) }

    private var currentApproval: WalkLoop.Approval? {
        guard UIApplication.shared.applicationState == .active,
              let session, let connection, connection.state == .connected,
              let summary = connection.session(session), summary.shared, summary.acceptsPrompts,
              let timeline = connection.existingTimeline(for: session), timeline.isLive,
              let item = timeline.openPermissions.last, item.isOpen,
              item.expiresAt.map({ $0 > Date() }) ?? true,
              item.tool.name != "AskUserQuestion", !item.isQuestion, !item.isTerminalWait,
              !item.options.contains(where: { $0.kind == .other }),
              !connection.isApproverOnlyForCurrentUser(tool: item.tool, cwd: summary.cwd),
              !connection.isSendingPermissionAnswer(session: session, request: item.request) else { return nil }
        let title = item.tool.kind == .execute
            ? (["command", "CommandLine", "Command"].lazy.compactMap { item.tool.input[$0]?.string }.first ?? item.tool.title)
            : item.tool.title
        guard !title.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else { return nil }
        return WalkLoop.Approval(request: item.request, title: title, options: item.options)
    }

    private func repeatReading() {
        guard let session, let connection, let summary = connection.session(session),
              let timeline = connection.existingTimeline(for: session) else { return }
        if let item = timeline.openPermissions.last {
            approvalNeeded(item, summary: summary)
        } else if let reply = timeline.latestReply {
            nextReadingId = reply.id
            run(loop.turnEnded(reply: reply.text))
        } else {
            run(loop.feedback("There's no reply to read yet."))
        }
    }

    private func announceNext() {
        let others = machines?.sessions.filter { $0.shared && $0.id != session && $0.status.needsUser } ?? []
        guard let next = others.first(where: { $0.status == .needsApproval })
                ?? others.first(where: { $0.status == .waiting }) else {
            return run(loop.feedback("Nothing else needs you."))
        }
        let name = next.name ?? next.repoName
        let machine = machines?.machineName(of: next.id).map { " on \($0)" } ?? ""
        let need = next.status == .needsApproval ? "needs approval" : "is waiting for a reply"
        run(loop.feedback("\(next.agent.displayName) in \(name)\(machine) \(need). Open \(name) from the session list."))
    }

    /// You tapped into the box or the dictation button.
    func takeOver() { if isOn { run(loop.takeOver()) } }

    /// The box sent its message (walk mode's or yours).
    func boxSent() {
        if loop.isConfirming { takeOver() }
        else { loop.sent() }
    }

    /// Headphones taken out: stop at once (nothing goes to the speaker). Put back
    /// in: the next reply is read.
    private func routeChanged() {
        let now = Headphones.connected
        guard now != headphones else { return }
        headphones = now
        if !now { run(loop.stop()) }
    }

    private func step() {
        guard isOn, headphones else { return }
        guard Headphones.connected else { routeChanged(); return }
        let now = Date()
        switch loop.phase {
        case .reading:
            // Done, stopped by hand, or never started (nothing to read).
            if speaker.speakingId != readingId {
                run(loop.readingEnded(at: now, completed: speaker.finishedVerbatimId == readingId))
            }
        case .listening:
            if !dictationStarted, dictation.state == .listening {
                dictationStarted = true
                if loop.isConfirming { loop.microphoneReady(at: now) }
            }
            let approval = currentApproval
            let enabled = voiceApprovalOn
            if dictation.state == .denied || dictation.state == .unavailable {
                return run(loop.listeningEnded(at: now, approval: approval, voiceApprovalOn: enabled))
            }
            guard dictationStarted else { return run(loop.tick(at: now, approval: approval, voiceApprovalOn: enabled)) }
            loop.heard(dictation.transcript, at: now)
            if !dictation.isListening {
                run(loop.listeningEnded(at: now, approval: approval, voiceApprovalOn: enabled))
            } else {
                run(loop.tick(at: now, approval: approval, voiceApprovalOn: enabled))
            }
        case .idle, .sending:
            break
        }
    }

    private func run(_ effects: [WalkLoop.Effect]) {
        for effect in effects {
            switch effect {
            case .speak(let text), .readBack(let text):
                readings += 1
                let id = nextReadingId ?? "walk-\(readings)"
                nextReadingId = nil
                readingId = id
                speaker.speak(text, id: id, agent: agent, verbatimOnPhone: loop.isConfirming, headphonesOnly: true)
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
            case .interrupt:
                if let session, let connection, connection.state == .connected,
                   connection.session(session)?.isStoppable == true {
                    connection.interrupt(session)
                    run(loop.feedback("Stopped."))
                } else {
                    run(loop.feedback("There's no active turn to stop."))
                }
            case .readAgain:
                repeatReading()
            case .next:
                announceNext()
            case .listenForCancellation:
                dictationStarted = false
                Task {
                    guard self.loop.isConfirming, self.loop.phase == .listening else { return }
                    await self.dictation.start(walkMode: true)
                }
            case .resolve(let answer):
                if let session, connection?.resolvePermission(session: session, request: answer.request,
                                                               option: answer.option.id) == true {
                    run(loop.feedback(answer.approves ? "Approved." : "Denied.", listen: false))
                } else {
                    run(loop.feedback("Your answer wasn't sent.", listen: false))
                }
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
