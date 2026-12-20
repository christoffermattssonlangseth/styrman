// Inbox walk mode: the cards that need you, read one at a time through AirPods and
// decided with spoken commands, so a walk needs no screen.
//
// It builds on Walk mode (WalkMode.swift): the same words (`WalkCommand`: approve,
// deny, next, read again), the same Speaker and Dictation, the same headphones-only
// rule. What is new: it follows the whole Inbox instead of one session, and answers
// agent questions by option number.
//
// Three small pieces, the first two pure and tested:
// - InboxWalkCommand: what you said, as a command.
// - WalkCard / InboxWalkQueue: what is read, in which order, and what a command does.
// - InboxWalk: carries it out (speaks, listens, sends the answer).
//
// It never answers by itself: a card is decided only by your words, and cards that
// are destructive, free text, several-choice or terminal waits are read with
// "look at your phone" and cannot be decided by voice.

import AVFoundation
import AudioToolbox
import CallKit
import Foundation
import Observation
import UIKit

// MARK: Commands

enum InboxWalkCommand: Equatable {
    case approve, deny, option(Int), next, repeatCard, stopWalking

    /// A whole utterance: other talk is not a command (it is dropped).
    static func parse(_ utterance: String) -> Self? {
        let plain = utterance.lowercased()
            .components(separatedBy: .punctuationCharacters).joined()
            .split(whereSeparator: \.isWhitespace).joined(separator: " ")
        switch plain {
        case "stop walking", "stop walk", "stop walk mode", "end walk mode", "end walking",
             "stopp promenaden", "sluta gå": return .stopWalking
        default: break
        }
        // The words walk mode already knows (approve, deny, next, read again).
        switch WalkCommand.parse(plain) {
        case .approve: return .approve
        case .deny: return .deny
        case .next: return .next
        case .readAgain: return .repeatCard
        default: break
        }
        var words = plain.split(separator: " ").map(String.init)
        for lead in ["option", "number", "alternativ", "nummer", "answer", "choose", "pick"] where words.first == lead {
            words.removeFirst()
        }
        guard words.count == 1, let n = numbers[words[0]] else { return nil }
        return .option(n)
    }

    private static let numbers: [String: Int] = [
        "1": 1, "one": 1, "ett": 1, "en": 1, "2": 2, "two": 2, "to": 2, "too": 2, "två": 2,
        "3": 3, "three": 3, "tre": 3, "4": 4, "four": 4, "for": 4, "fyra": 4,
    ]
}

// MARK: Cards

/// One thing in the Inbox that needs you, as it is read out.
struct WalkCard: Equatable, Identifiable {
    struct Choice: Equatable {
        /// A few words.
        let label: String
        /// What is sent for it.
        let option: String
    }
    enum Kind: Equatable { case approval, question, reply, terminal }

    /// Options read out and accepted by number: more than this is for the screen.
    static let maxChoices = 4

    let id: String
    let sessionId: String
    let request: String?
    let kind: Kind
    /// "Claude in styrman on the studio Mac".
    let heading: String
    /// What it asks, spoken.
    let ask: String
    /// Numbered answers (a question's options).
    let choices: [Choice]
    let approveOption: String?
    let denyOption: String?
    /// Why voice cannot decide this one (nil: it can).
    let lookAtPhone: String?

    var decidableByVoice: Bool { lookAtPhone == nil }

    /// Everything said for the card; `intro` leads the first card of a walk.
    func spoken(intro: String? = nil) -> String {
        var parts: [String] = []
        if let intro { parts.append(intro) }
        parts.append("\(heading) \(ask)")
        if let lookAtPhone {
            parts.append(lookAtPhone)
        } else if kind == .question {
            parts.append(choices.enumerated().map { "\($0.offset + 1), \($0.element.label)." }.joined(separator: " "))
            parts.append("Say the number.")
        } else {
            let words = [approveOption == nil ? nil : "approve", denyOption == nil ? nil : "deny"].compactMap { $0 }
            parts.append(words.isEmpty ? "Look at your phone to decide." : "Say \(words.joined(separator: " or ")).")
        }
        return parts.joined(separator: " ")
    }

    enum Outcome: Equatable {
        case send(option: String, said: String)
        case say(String)
        case skip, again, stop
    }

    /// What a command does to this card.
    func outcome(for command: InboxWalkCommand) -> Outcome {
        switch command {
        case .stopWalking: return .stop
        case .next: return .skip
        case .repeatCard: return .again
        case .approve:
            if lookAtPhone != nil { return .say("Look at your phone for this one.") }
            guard kind == .approval, let approveOption else {
                return .say(kind == .question ? "Say the number of an option." : "I can't approve this one by voice.")
            }
            return .send(option: approveOption, said: "Approved.")
        case .deny:
            if lookAtPhone != nil { return .say("Look at your phone for this one.") }
            guard kind == .approval, let denyOption else {
                return .say(kind == .question ? "Say the number of an option." : "I can't deny this one by voice.")
            }
            return .send(option: denyOption, said: "Denied.")
        case .option(let n):
            if lookAtPhone != nil { return .say("Look at your phone for this one.") }
            guard kind == .question else { return .say("This one isn't a question. Say approve or deny.") }
            guard choices.indices.contains(n - 1) else { return .say("There is no option \(n).") }
            return .send(option: choices[n - 1].option, said: "Answered \(choices[n - 1].label).")
        }
    }

    // MARK: Building

    /// A card for one session that needs you. `canDecide`: the daemon would take a
    /// phone answer right now (live, shared, not approver-only, not already sending).
    static func make(sessionId: String, updatedMs: Int64, agent: String, repo: String, machine: String?,
                     permission: PermissionItem?, title: String, replyText: String?, canDecide: Bool) -> WalkCard {
        let heading = "\(agent) in \(repo)" + (machine.map { " on \($0)" } ?? "")
        guard let p = permission, p.isOpen else {
            let said = replyText.map { brief($0, words: 28) }.flatMap { $0.isEmpty ? nil : $0 }
            return WalkCard(id: "\(sessionId)|reply|\(updatedMs)", sessionId: sessionId, request: nil, kind: .reply,
                            heading: heading,
                            ask: said.map { "is waiting for you: \($0)" } ?? "is waiting for you.",
                            choices: [], approveOption: nil, denyOption: nil,
                            lookAtPhone: "It needs a typed answer. Look at your phone.")
        }
        let id = "\(sessionId)|\(p.request)"
        if p.isTerminalWait {
            return WalkCard(id: id, sessionId: sessionId, request: p.request, kind: .terminal, heading: heading,
                            ask: "is waiting for you in the terminal.", choices: [], approveOption: nil, denyOption: nil,
                            lookAtPhone: "Look at your phone.")
        }
        if p.tool.name == "AskUserQuestion" {
            let questions = AgentQuestion.all(in: p.tool.input)
            let first = questions.first
            let ask = first.map { "asks: \(brief($0.question, words: 30))" } ?? "has a question."
            // One single-choice question with a few options can be answered by number.
            guard questions.count == 1, let q = first, !q.multiSelect, p.isQuestion, canDecide,
                  (2...maxChoices).contains(q.options.count) else {
                let why = first?.multiSelect == true ? "You can pick several. Look at your phone."
                    : questions.count > 1 ? "There are several questions. Look at your phone."
                    : "Look at your phone to answer."
                return WalkCard(id: id, sessionId: sessionId, request: p.request, kind: .question, heading: heading,
                                ask: ask, choices: [], approveOption: nil, denyOption: nil, lookAtPhone: why)
            }
            let choices = q.options.compactMap { o -> Choice? in
                AgentQuestion.option([q.question: o.label]).map { Choice(label: brief(o.label, words: 6), option: $0) }
            }
            guard choices.count == q.options.count else {
                return WalkCard(id: id, sessionId: sessionId, request: p.request, kind: .question, heading: heading,
                                ask: ask, choices: [], approveOption: nil, denyOption: nil,
                                lookAtPhone: "Look at your phone to answer.")
            }
            return WalkCard(id: id, sessionId: sessionId, request: p.request, kind: .question, heading: heading,
                            ask: ask, choices: choices, approveOption: nil, denyOption: nil, lookAtPhone: nil)
        }
        let what = p.tool.kind == .execute ? "wants to run: \(brief(title, words: 28, chars: 160))."
            : "needs your approval: \(brief(title, words: 28, chars: 160))."
        let approve = p.options.first { $0.kind == .allowOnce }?.id
        let deny = p.options.first { $0.kind == .rejectOnce }?.id
        // Custom answers (anything beyond allow once / reject once) belong on the screen.
        let unusual = p.options.contains { $0.kind == .other }
        let reason: String? =
            looksDestructive(title: title, kind: p.tool.kind) ? "This one looks destructive. Look at your phone."
            : !canDecide ? "Look at your phone to decide."
            : unusual || (approve == nil && deny == nil) ? "Look at your phone to decide."
            : nil
        return WalkCard(id: id, sessionId: sessionId, request: p.request, kind: .approval, heading: heading,
                        ask: what, choices: [], approveOption: approve, denyOption: deny, lookAtPhone: reason)
    }

    /// Commands that delete, overwrite or force: never decided by voice.
    static func looksDestructive(title: String, kind: ToolKind) -> Bool {
        if kind == .delete { return true }
        let t = " " + title.lowercased() + " "
        let marks = [" rm ", "rm -", " rmdir ", " sudo ", "--force", " -f ", "push -f", "reset --hard", "clean -f", "clean -d",
                     "checkout .", "restore .", "branch -d", "drop table", "drop database", "truncate ", "delete from",
                     " mkfs", " dd ", "chmod -r", "chown -r", "kill -9", "pkill", "> /dev/", " shred ", " trash "]
        return marks.contains { t.contains($0) }
    }

    /// A few words of something longer: no markdown marks, cut at a word.
    static func brief(_ text: String, words: Int, chars: Int = 400) -> String {
        let cleaned = text.replacingOccurrences(of: "`", with: "").replacingOccurrences(of: "*", with: "")
            .replacingOccurrences(of: "#", with: "")
        let all = cleaned.split(whereSeparator: \.isWhitespace)
        var out = all.prefix(words).joined(separator: " ")
        if out.count > chars { out = String(out.prefix(chars)) }
        return out + (all.count > words || cleaned.count > chars ? ", and more" : "")
    }
}

// MARK: Queue

/// The order cards are read in. The Inbox's order decides what comes next, but a
/// card that is being read never moves, and cards arriving mid-read wait their turn.
struct InboxWalkQueue: Equatable {
    private(set) var current: WalkCard?
    /// Not yet read, in Inbox order.
    private(set) var pending: [WalkCard] = []
    private(set) var skipped: Set<String> = []
    private(set) var decided: Set<String> = []
    private var known: Set<String> = []
    private var seeded = false
    private var arrivals: [WalkCard] = []

    /// Skipped cards, still in the Inbox.
    var skippedCount: Int { skipped.count }
    var isEmpty: Bool { current == nil && pending.isEmpty }

    /// The Inbox now: its cards, most urgent first. Returns true when the card being
    /// read is gone (answered elsewhere, or no longer needs you).
    @discardableResult
    mutating func sync(_ cards: [WalkCard]) -> Bool {
        let ids = Set(cards.map(\.id))
        if seeded { arrivals += cards.filter { !known.contains($0.id) } }
        seeded = true
        known.formUnion(ids)
        skipped.formIntersection(ids)
        decided.formIntersection(ids)
        var gone = false
        if let c = current, !ids.contains(c.id) { current = nil; gone = true }
        pending = cards.filter { $0.id != current?.id && !skipped.contains($0.id) && !decided.contains($0.id) }
        return gone
    }

    /// Cards that appeared since the last call (not the ones there from the start).
    mutating func takeArrivals() -> [WalkCard] {
        defer { arrivals = [] }
        return arrivals.filter { a in pending.contains { $0.id == a.id } || current?.id == a.id }
    }

    /// Start on the next card.
    @discardableResult
    mutating func advance() -> WalkCard? {
        guard current == nil, !pending.isEmpty else { return current }
        current = pending.removeFirst()
        return current
    }

    /// "Next": it stays in the Inbox, and is not read again this walk.
    mutating func skip() {
        guard let c = current else { return }
        skipped.insert(c.id)
        current = nil
    }

    /// Answered.
    mutating func finish() {
        guard let c = current else { return }
        decided.insert(c.id)
        current = nil
    }
}

// MARK: Running it

@MainActor @Observable
final class InboxWalk {
    static let shared = InboxWalk()
    /// The setting (Inbox and Settings): off unless you turn it on.
    static let key = "walkInbox"

    private(set) var isOn = false
    /// One line for the screen: what walk mode is doing.
    private(set) var status = ""
    private(set) var queue = InboxWalkQueue()

    private enum Phase: Equatable { case picking, reading, listening, empty }
    private enum After { case listen, pick, shutdown }

    private var phase = Phase.picking
    private var after = After.listen
    private weak var machines: Machines?
    private let speaker = Speaker.shared
    private let dictation = Dictation()
    private var readingId: String?
    private var readings = 0
    private var introduced = false
    private var announcedEmpty = false
    private var paused = false
    private var ticks = 0
    private var heard = ""
    private var heardAt = Date()
    private var listenStartedAt = Date()
    private var ticker: Task<Void, Never>?
    private let callObserver = CXCallObserver()

    /// Seconds a phrase must be unchanged before it counts as said.
    static let settle: TimeInterval = 0.9

    func setOn(_ on: Bool, machines: Machines) {
        self.machines = machines
        if on { turnOn() } else { turnOff() }
    }

    private func turnOn() {
        guard !isOn else { return }
        isOn = true
        queue = InboxWalkQueue()
        phase = .picking
        introduced = false
        announcedEmpty = false
        paused = false
        status = "Starting"
        UIApplication.shared.isIdleTimerDisabled = true
        ticker = Task { @MainActor [weak self] in
            while !Task.isCancelled {
                do { try await Task.sleep(for: .milliseconds(250)) } catch { break }
                self?.step()
            }
        }
    }

    private func turnOff() {
        guard isOn else { return }
        isOn = false
        ticker?.cancel()
        ticker = nil
        if readingId != nil { speaker.stop() }
        dictation.stop()
        readingId = nil
        status = ""
        UIApplication.shared.isIdleTimerDisabled = false
    }

    /// "Stop walking" said: the setting goes off (which switches this off).
    private func switchSettingOff() {
        UserDefaults.standard.set(false, forKey: Self.key)
        turnOff()
    }

    // MARK: Loop

    private var onCall: Bool {
        callObserver.calls.contains { !$0.hasEnded }
    }

    private func step() {
        guard isOn else { return }
        // Not out loud, not in a call, not while the app isn't in front.
        let blocked = !Headphones.connected || onCall || UIApplication.shared.applicationState != .active
        if blocked {
            if !paused {
                paused = true
                if readingId != nil { speaker.stop() }
                dictation.stop()
                status = onCall ? "Paused: on a call" : !Headphones.connected ? "Paused: no headphones" : "Paused"
            }
            return
        }
        if paused {
            // Back: say the card again from the start.
            paused = false
            if queue.current != nil { read(queue.current, after: .listen) }
        }
        ticks += 1
        if ticks % 4 == 1 { syncInbox() }
        switch phase {
        case .picking: pick()
        case .empty:
            if queue.advance() != nil {
                announcedEmpty = false
                AudioServicesPlaySystemSound(1113)
                _ = queue.takeArrivals()
                read(queue.current, after: .listen)
            }
        case .reading:
            if speaker.speakingId != readingId { readingEnded() }
        case .listening:
            listen()
        }
    }

    private func syncInbox() {
        let gone = queue.sync(cards())
        guard gone else { return }
        // Answered elsewhere while it was read or waited: move on.
        if readingId != nil { speaker.stop() }
        dictation.stop()
        readingId = nil
        phase = .picking
    }

    private func pick() {
        if queue.current == nil, queue.advance() == nil {
            guard !announcedEmpty else { phase = .empty; return }
            announcedEmpty = true
            status = "Nothing left"
            let left = queue.skippedCount
            let tail = left > 0 ? " \(left) skipped are still in your Inbox." : ""
            speak("Nothing needs you right now.\(tail) I'll tell you when something does.", after: .pick)
            return
        }
        _ = queue.takeArrivals()
        guard let card = queue.current else { return }
        var intro: String?
        if !introduced {
            introduced = true
            let n = queue.pending.count + 1
            intro = n == 1 ? "One card needs you." : "\(n) cards need you."
        }
        read(card, after: .listen, intro: intro)
    }

    private func read(_ card: WalkCard?, after: After, intro: String? = nil) {
        guard let card else { return }
        status = "Reading"
        speak(card.spoken(intro: intro), after: after)
    }

    private func speak(_ text: String, after: After) {
        readings += 1
        let id = "inbox-walk-\(readings)"
        readingId = id
        self.after = after
        phase = .reading
        speaker.speak(text, id: id, agent: queue.current.map { agentKind(of: $0) } ?? .unknown,
                      verbatimOnPhone: false, headphonesOnly: true)
    }

    private func agentKind(of card: WalkCard) -> AgentKind {
        machines?.connection(for: card.sessionId).session(card.sessionId)?.agent ?? .unknown
    }

    private func readingEnded() {
        readingId = nil
        switch after {
        case .shutdown: switchSettingOff()
        case .pick: phase = queue.isEmpty ? .empty : .picking
        case .listen: startListening()
        }
    }

    private func startListening() {
        phase = .listening
        status = "Listening"
        heard = ""
        heardAt = Date()
        listenStartedAt = Date()
        AudioServicesPlaySystemSound(1113)
        Task { await dictation.start(walkMode: true) }
    }

    private func listen() {
        let said = dictation.transcript
        let now = Date()
        if said != heard { heard = said; heardAt = now }
        // Whole phrase, once it has stopped changing.
        if !said.isEmpty, now.timeIntervalSince(heardAt) >= Self.settle {
            dictation.stop()
            if let command = InboxWalkCommand.parse(said) { return handle(command) }
            return startListeningAgain()
        }
        // Recognition ends by itself after a while (or never started): listen again.
        if !dictation.isListening, dictation.state != .starting, now.timeIntervalSince(listenStartedAt) > 1 {
            if dictation.state == .denied || dictation.state == .unavailable {
                status = "Can't listen"
                return
            }
            if let command = InboxWalkCommand.parse(said) { return handle(command) }
            startListeningAgain()
        }
    }

    private func startListeningAgain() {
        heard = ""
        heardAt = Date()
        listenStartedAt = Date()
        Task { await dictation.start(walkMode: true) }
    }

    private func handle(_ command: InboxWalkCommand) {
        guard let card = queue.current else { return }
        switch card.outcome(for: command) {
        case .stop:
            speak("Walk mode off.", after: .shutdown)
        case .skip:
            queue.skip()
            phase = .picking
        case .again:
            read(card, after: .listen)
        case .say(let text):
            speak(text, after: .listen)
        case .send(let option, let said):
            guard let machines, let live = liveRequest(card), live == card.request else {
                speak("That one changed. Moving on.", after: .pick)
                queue.skip()
                return
            }
            if machines.connection(for: card.sessionId)
                .resolvePermission(session: card.sessionId, request: live, option: option) {
                queue.finish()
                speak(said, after: .pick)
            } else {
                speak("Your answer wasn't sent. Look at your phone.", after: .listen)
            }
        }
    }

    // MARK: The Inbox, as cards

    /// The request still open for the card's session, when a voice answer is allowed.
    private func liveRequest(_ card: WalkCard) -> String? {
        guard let machines, let request = card.request else { return nil }
        let connection = machines.connection(for: card.sessionId)
        guard let item = openItem(card.sessionId, connection), item.request == request,
              canDecide(item, session: card.sessionId, connection: connection) else { return nil }
        return request
    }

    private func openItem(_ session: String, _ connection: DaemonConnection) -> PermissionItem? {
        guard let item = connection.existingTimeline(for: session)?.openPermissions.last, item.isOpen else { return nil }
        return item
    }

    private func canDecide(_ item: PermissionItem, session: String, connection: DaemonConnection) -> Bool {
        guard connection.state == .connected, let summary = connection.session(session), summary.shared,
              summary.acceptsPrompts, connection.existingTimeline(for: session)?.isLive == true,
              item.expiresAt.map({ $0 > Date() }) ?? true,
              !connection.isApproverOnlyForCurrentUser(tool: item.tool, cwd: summary.cwd),
              !connection.isSendingPermissionAnswer(session: session, request: item.request) else { return false }
        return true
    }

    /// What the Inbox shows as needing you, in its order (no team claim filter).
    private func cards() -> [WalkCard] {
        guard let machines else { return [] }
        let connected = machines.all.filter { $0.state == .connected }
        let sessions = InboxFilter.visible(connected.flatMap(\.sessions), cleared: InboxCleared.load()) { s in
            machines.connection(for: s.id).existingTimeline(for: s.id)?.openPermissions.last?.isOpen == true
        }
        return sessions.map { s in
            let connection = machines.connection(for: s.id)
            let timeline = connection.existingTimeline(for: s.id)
            let item = openItem(s.id, connection)
            return WalkCard.make(
                sessionId: s.id, updatedMs: s.updatedMs, agent: s.agent.displayName, repo: InboxLabel.primary(s),
                machine: machines.machineName(of: s.id), permission: item,
                title: item.map { displayTitle($0.tool, cwd: s.cwd) } ?? "",
                replyText: timeline?.latestReply?.text,
                canDecide: item.map { canDecide($0, session: s.id, connection: connection) } ?? false)
        }
    }
}
