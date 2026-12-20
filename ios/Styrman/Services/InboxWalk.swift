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
// "look at your phone" and cannot be decided by voice. Spoken approval is only for
// commands on a short list of read-only, test and build commands that fit the
// spoken summary in full; a decision is only taken from the recognizer's final
// result being exactly one command, never from a partial.

import AVFoundation
import AudioToolbox
import CallKit
import Foundation
import Intents
import Observation
import UIKit

// MARK: Commands

enum InboxWalkCommand: Equatable {
    case approve, deny, option(Int), next, repeatCard, stopWalking, confirm

    /// A whole utterance: other talk is not a command (it is dropped).
    static func parse(_ utterance: String) -> Self? {
        let plain = utterance.lowercased()
            .components(separatedBy: .punctuationCharacters).joined()
            .split(whereSeparator: \.isWhitespace).joined(separator: " ")
        switch plain {
        case "confirm", "bekräfta": return .confirm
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
        "3": 3, "three": 3, "tre": 3, "4": 4, "four": 4, "fyra": 4,
    ]
}

// MARK: Commands that may be approved by voice

/// Spoken approval is for a short list only: read-only commands, and the test and
/// build commands. Plain words only (no pipes, redirects, substitutions or quotes),
/// and the whole command must fit what is read out.
enum SpokenSafe {
    static let maxChars = 160
    static let maxWords = 28

    static func fits(_ text: String) -> Bool {
        text.count <= maxChars && text.split(whereSeparator: \.isWhitespace).count <= maxWords
    }

    private static let plain = CharacterSet.alphanumerics.union(CharacterSet(charactersIn: " _-./:=@,+"))

    /// Flags that make an otherwise harmless command run something or write a file.
    private static let blocked: Set<String> = [
        "--pre", "--pre-glob", "-o", "--output", "-s", "--set", "-exec", "--exec", "--ext-diff", "--textconv",
        "--config", "--manifest-path", "--target-dir", "--out-dir",
    ]
    private static let readOnly: Set<String> = [
        "ls", "pwd", "cat", "head", "tail", "wc", "grep", "rg", "echo", "which", "date", "whoami", "tree", "du", "df",
        "uname", "stat", "file",
    ]
    private static let gitRead: Set<String> = [
        "status", "diff", "log", "show", "rev-parse", "ls-files", "blame", "describe",
    ]
    private static let testAndBuild: [[String]] = [
        ["cargo", "test"], ["cargo", "build"], ["cargo", "check"], ["cargo", "clippy"],
        ["swift", "test"], ["swift", "build"],
        ["npm", "test"], ["npm", "run", "test"], ["npm", "run", "build"], ["npm", "run", "lint"],
        ["pnpm", "test"], ["yarn", "test"], ["pytest"],
        ["go", "test"], ["go", "build"], ["go", "vet"],
        ["make", "test"], ["make", "check"], ["make", "build"],
    ]
    private static let checkArgs: Set<String> = ["build", "app", "rust", "defaults", "removals"]

    /// An option that can carry a value, write a file or run something: never by voice.
    static func riskyFlag(_ token: String) -> Bool {
        guard token.hasPrefix("-") else { return false }
        let t = token.lowercased()
        return t.contains("=") || t.contains("output") || t.contains("exec") || blocked.contains(t)
    }

    /// Whether this exact text may be approved by voice. It must be the very text that is
    /// read out: speech cleanup (which shortens paths, says "and" for `&&`…) must leave it
    /// unchanged, so what is heard is what is approved.
    static func allows(_ command: String) -> Bool {
        let c = command.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !c.isEmpty, fits(c), c.unicodeScalars.allSatisfy(plain.contains),
              SpeechText.clean(c) == c, SpeechText.paragraphs(SpeechText.clean(c)) == [c] else { return false }
        let w = c.split(separator: " ").map(String.init)
        if w.dropFirst().contains(where: riskyFlag) { return false }
        guard let first = w.first else { return false }
        let rest = Array(w.dropFirst())
        if first == "scripts/check" || first == "./scripts/check" { return rest.allSatisfy(checkArgs.contains) }
        if first == "git" {
            guard let sub = rest.first else { return false }
            let args = rest.dropFirst()
            if sub == "branch" { return args.allSatisfy { ["-a", "-v", "-vv", "-r", "--list"].contains($0) } }
            if sub == "remote" { return args.allSatisfy { $0 == "-v" } }
            return gitRead.contains(sub)
        }
        if readOnly.contains(first) { return true }
        for prefix in testAndBuild where w.starts(with: prefix) { return true }
        return false
    }

    /// The command as the card reads it, when that is the whole command: the shown
    /// title equals it, or it is the title after a leading `cd <session folder> &&`.
    static func spokenCommand(title: String, command: String?) -> String? {
        guard let command else { return nil }
        let t = title.trimmingCharacters(in: .whitespacesAndNewlines)
        let c = command.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !t.isEmpty else { return nil }
        if t == c { return c }
        let tail = " && " + t
        guard c.hasPrefix("cd "), c.hasSuffix(tail) else { return nil }
        let cd = c.dropLast(tail.count)
        guard !cd.contains(where: { ";|&`$()<>\n".contains($0) }) else { return nil }
        return t
    }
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
    /// For an approval by voice: the exact command that was read and is on the list.
    var spokenCommand: String? = nil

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
        /// Sent at once (a denial).
        case send(option: String, said: String)
        /// Read back first; sent only when "confirm" follows.
        case ask(option: String, said: String, readback: String)
        case say(String)
        case skip, again, stop
    }

    /// What a command does to this card.
    func outcome(for command: InboxWalkCommand) -> Outcome {
        switch command {
        case .stopWalking: return .stop
        case .confirm: return .say("There is nothing to confirm.")
        case .next: return .skip
        case .repeatCard: return .again
        case .approve:
            if lookAtPhone != nil { return .say("Look at your phone for this one.") }
            guard kind == .approval, let approveOption else {
                return .say(kind == .question ? "Say the number of an option." : "I can't approve this one by voice.")
            }
            return .ask(option: approveOption, said: "Approved.",
                        readback: "Approve \(spokenCommand ?? ask)? Say confirm.")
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
            return .ask(option: choices[n - 1].option, said: "Answered \(choices[n - 1].label).",
                        readback: "Answer \(choices[n - 1].label)? Say confirm.")
        }
    }

    // MARK: Building

    /// A card for one open request (or, with no request, a session waiting for a
    /// reply). `title` is how the request is shown, `command` the full command as the
    /// agent sent it. `canDecide`: the daemon would take a phone answer right now.
    static func make(sessionId: String, updatedMs: Int64, agent: String, repo: String, machine: String?,
                     permission: PermissionItem?, title: String, command: String? = nil,
                     replyText: String?, canDecide: Bool) -> WalkCard {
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
            func screenOnly(_ why: String) -> WalkCard {
                WalkCard(id: id, sessionId: sessionId, request: p.request, kind: .question, heading: heading,
                         ask: ask, choices: [], approveOption: nil, denyOption: nil, lookAtPhone: why)
            }
            // One single-choice question with a few options can be answered by number.
            guard questions.count == 1, let q = first, !q.multiSelect, p.isQuestion, canDecide,
                  (2...maxChoices).contains(q.options.count) else {
                return screenOnly(first?.multiSelect == true ? "You can pick several. Look at your phone."
                                  : questions.count > 1 ? "There are several questions. Look at your phone."
                                  : "Look at your phone to answer.")
            }
            let choices = q.options.compactMap { o -> Choice? in
                AgentQuestion.option([q.question: o.label]).map { Choice(label: brief(o.label, words: 6), option: $0) }
            }
            guard choices.count == q.options.count else { return screenOnly("Look at your phone to answer.") }
            return WalkCard(id: id, sessionId: sessionId, request: p.request, kind: .question, heading: heading,
                            ask: ask, choices: choices, approveOption: nil, denyOption: nil, lookAtPhone: nil)
        }
        let approve = p.options.first { $0.kind == .allowOnce }?.id
        let deny = p.options.first { $0.kind == .rejectOnce }?.id
        // Voice may decide only a command on the short list that is read in full.
        let spoken = p.tool.kind == .execute ? SpokenSafe.spokenCommand(title: title, command: command) : nil
        var reason: String?
        if !canDecide || (approve == nil && deny == nil) || p.options.contains(where: { $0.kind == .other }) {
            reason = "Look at your phone to decide."
        } else if let spoken, !SpokenSafe.fits(spoken) {
            reason = "It is too long to read out. Look at your phone."
        } else if let spoken, SpokenSafe.allows(spoken) {
            reason = nil
        } else {
            reason = "I only approve simple read-only, test and build commands by voice. Look at your phone."
        }
        let shown = reason == nil ? (spoken ?? title) : brief(title, words: 28, chars: 160)
        let what = p.tool.kind == .execute ? "wants to run: \(shown)." : "needs your approval: \(shown)."
        return WalkCard(id: id, sessionId: sessionId, request: p.request, kind: .approval, heading: heading,
                        ask: what, choices: [], approveOption: approve, denyOption: deny, lookAtPhone: reason,
                        spokenCommand: reason == nil ? spoken : nil)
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

// MARK: One walk mode at a time

/// Walk mode for one session and Inbox walk mode both talk and listen: turning one
/// on turns the other off.
@MainActor
enum WalkExclusive {
    private static var owner: AnyObject?
    private static var stop: (() -> Void)?

    static func claim(_ who: AnyObject, stop: @escaping () -> Void) {
        if let owner, owner !== who { let previous = Self.stop; Self.owner = nil; Self.stop = nil; previous?() }
        owner = who
        self.stop = stop
    }

    static func release(_ who: AnyObject) {
        guard owner === who else { return }
        owner = nil
        stop = nil
    }
}

// MARK: Reading and confirming, as decisions

/// What to do when a reading stops being heard.
enum WalkReadEnd: Equatable {
    case proceed, retry, giveUp

    /// `finished`: it ran to its end. `needsFinish`: listening follows, so only a whole
    /// reading will do. A cut-off one is read again twice, then given up.
    static func decide(finished: Bool, needsFinish: Bool, interrupts: Int) -> Self {
        if finished || !needsFinish { return .proceed }
        return interrupts < 2 ? .retry : .giveUp
    }
}

/// What the daemon's word on a sent answer means.
enum InboxWalkConfirm {
    enum Verdict: Equatable {
        case pending
        /// Resolved here, with the option that was sent: say what was said.
        case confirmed(String)
        /// Resolved some other way: say what really happened.
        case other(String)
    }

    static func verdict(resolution: (outcome: PermissionOutcome, by: Resolver)?, sentOption: String,
                        deviceId: String?, said: String) -> Verdict {
        guard let (outcome, by) = resolution else { return .pending }
        switch outcome {
        case .selected(let option, let kind):
            if case .phone(let device) = by, device == deviceId, option == sentOption { return .confirmed(said) }
            let what = kind.isAllow ? "approved" : kind == .other ? "answered" : "denied"
            let who: String = switch by {
            case .phone(let device): device == deviceId ? "from this phone, with another answer" : "from another phone"
            case .terminal: "in the terminal"
            case .otherClient: "elsewhere"
            case .daemon: "by Styrman"
            }
            return .other("Not as you said: it was \(what) \(who).")
        case .sentUnconfirmed: return .other("The answer was sent but not confirmed. Look at your phone.")
        case .cancelled: return .other("That request was closed.")
        case .timedOut: return .other("That request timed out.")
        }
    }
}

// MARK: Running it

@MainActor @Observable
final class InboxWalk {
    static let shared = InboxWalk()
    /// The setting (Inbox and Settings): off unless you turn it on.
    static let key = "walkInbox"
    /// Quiet this long and it stops listening (and says so).
    static let quietLimit: TimeInterval = 120
    /// Seconds to say "confirm" after an answer is read back.
    static let confirmWindow: TimeInterval = 8

    private(set) var isOn = false
    /// One line for the screen: what walk mode is doing.
    private(set) var status = ""
    private(set) var queue = InboxWalkQueue()
    /// The Inbox's team filter, set by the Inbox view; the walk follows it.
    var claimFilter: InboxClaimFilter = .all

    private enum Phase: Equatable { case picking, reading, listening, confirming, asleep }
    private enum After { case listen, pick, shutdown, sleep }
    /// An answer sent and not yet confirmed by the daemon.
    private struct Sending { let card: WalkCard; let option: String; let said: String; let since: Date }
    /// An answer read back, waiting for "confirm" (the window starts when listening does).
    private struct Awaiting { let card: WalkCard; let option: String; let said: String; var deadline: Date? }

    private var phase = Phase.picking
    private var after = After.listen
    private weak var machines: Machines?
    private let speaker = Speaker.shared
    private let dictation = Dictation()
    private var readingId: String?
    private var lastSpoken: (text: String, after: After)?
    private var interrupts = 0
    private var readings = 0
    private var introduced = false
    private var announcedEmpty = false
    private var otherItems = 0
    private var paused = false
    private var ticks = 0
    private var heard = ""
    /// Each microphone start has one; a start queued before the latest stop is dropped.
    private var micToken = 0
    private var awaiting: Awaiting?
    private var listenStartedAt = Date()
    private var lastActivity = Date()
    private var sending: Sending?
    private var sendFailed = false
    private var ticker: Task<Void, Never>?
    private let callObserver = CXCallObserver()

    func setOn(_ on: Bool, machines: Machines) {
        self.machines = machines
        if on { turnOn() } else { turnOff() }
    }

    private func turnOn() {
        guard !isOn else { return }
        // One walk mode at a time (the session's walk mode hands over).
        WalkExclusive.claim(self) { [weak self] in self?.switchSettingOff() }
        isOn = true
        queue = InboxWalkQueue()
        phase = .picking
        introduced = false
        announcedEmpty = false
        paused = false
        sending = nil
        awaiting = nil
        status = "Starting"
        FocusGate.askOnce()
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
        WalkExclusive.release(self)
        ticker?.cancel()
        ticker = nil
        stopAudio()
        readingId = nil
        status = ""
        UIApplication.shared.isIdleTimerDisabled = false
    }

    /// The setting goes off (which switches this off).
    private func switchSettingOff() {
        UserDefaults.standard.set(false, forKey: Self.key)
        turnOff()
    }

    private func stopAudio() {
        if readingId != nil { speaker.stop() }
        stopMic()
    }

    /// Stop our recorder at once. If the message box has the microphone, the audio
    /// session is left alone: it is theirs now.
    private func stopMic() {
        micToken += 1
        dictation.stop(releaseAudio: !Dictation.othersListening(besides: dictation))
        dictation.discardHeard()
    }

    // MARK: Loop

    private var pauseReason: String? {
        if !Headphones.connected { return "Paused: no headphones" }
        if callObserver.calls.contains(where: { !$0.hasEnded }) { return "Paused: on a call" }
        if UIApplication.shared.applicationState != .active { return "Paused" }
        // The message box's microphone has it: pause, and read the card again after.
        if Dictation.othersListening(besides: dictation) { return "Paused: dictating" }
        if FocusGate.isFocused { return "Paused: Focus is on" }
        return nil
    }

    private func step() {
        guard isOn else { return }
        if let reason = pauseReason {
            if !paused {
                paused = true
                stopAudio()
                status = reason
            }
            return
        }
        if paused {
            paused = false
            resume()
        }
        ticks += 1
        if ticks % 4 == 1 { syncInbox() }
        switch phase {
        case .picking: pick()
        case .reading: reading()
        case .listening: listen()
        case .confirming: confirm()
        case .asleep: asleep()
        }
    }

    /// Back from a pause: what was being read is read again, not counted as read.
    private func resume() {
        awaiting = nil
        switch phase {
        case .reading:
            if after == .shutdown { switchSettingOff() }
            else if after == .listen, let card = queue.current { read(card, after: .listen) }
            else { phase = .picking }
        case .listening:
            if let card = queue.current { read(card, after: .listen) } else { startListening(fresh: true) }
        case .picking, .confirming, .asleep: break
        }
    }

    private func syncInbox() {
        let gone = queue.sync(cards())
        // While an answer is being confirmed, that step watches the request itself.
        guard gone, phase != .confirming else { return }
        // Answered elsewhere while it was read or waited: move on.
        stopAudio()
        readingId = nil
        awaiting = nil
        phase = .picking
    }

    private func pick() {
        guard queue.current != nil || queue.advance() != nil else {
            guard !announcedEmpty else { return startListening(fresh: true) }
            announcedEmpty = true
            status = "Nothing left"
            var text = "Nothing needs you right now."
            if queue.skippedCount > 0 { text += " \(queue.skippedCount) skipped are still in your Inbox." }
            if otherItems > 0 { text += " \(otherItems) other items there are for the screen." }
            speak(text + " I'll tell you when something does.", after: .listen)
            return
        }
        announcedEmpty = false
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

    private func read(_ card: WalkCard, after: After, intro: String? = nil) {
        status = "Reading"
        speak(card.spoken(intro: intro), after: after)
    }

    private func speak(_ text: String, after: After) {
        stopMic()
        readings += 1
        let id = "inbox-walk-\(readings)"
        readingId = id
        self.after = after
        lastSpoken = (text, after)
        phase = .reading
        // Card text stays on the phone (never the Mac's voices) and follows the silent switch.
        speaker.speak(text, id: id, agent: queue.current.map { agentKind(of: $0) } ?? .unknown,
                      headphonesOnly: true, quiet: true)
    }

    private func agentKind(of card: WalkCard) -> AgentKind {
        machines?.connection(for: card.sessionId).session(card.sessionId)?.agent ?? .unknown
    }

    private func reading() {
        guard speaker.speakingId != readingId else { return }
        let id = readingId
        readingId = nil
        // Listening starts only after a reading ran to its end. One that was cut off
        // (a reply read aloud, a stop) is read again, twice at most; then walk mode rests.
        switch WalkReadEnd.decide(finished: speaker.finishedId == id, needsFinish: after == .listen,
                                  interrupts: interrupts) {
        case .proceed:
            interrupts = 0
            readingEnded()
        case .retry:
            interrupts += 1
            if let lastSpoken { speak(lastSpoken.text, after: lastSpoken.after) }
        case .giveUp:
            interrupts = 0
            awaiting = nil
            phase = .asleep
            status = "Couldn't finish reading"
        }
    }

    private func readingEnded() {
        switch after {
        case .shutdown: switchSettingOff()
        case .pick: phase = .picking
        case .listen: startListening(fresh: true)
        case .sleep:
            phase = .asleep
            status = "Stopped listening"
        }
    }

    private func startListening(fresh: Bool) {
        phase = .listening
        status = awaiting != nil ? "Say confirm" : queue.current == nil ? "Waiting for a card" : "Listening"
        heard = ""
        listenStartedAt = Date()
        if fresh { lastActivity = Date() }
        // The time to say "confirm" runs from when listening starts.
        if awaiting?.deadline == nil { awaiting?.deadline = Date().addingTimeInterval(Self.confirmWindow) }
        stopMic()
        if fresh, queue.current != nil { AudioServicesPlaySystemSound(1113) }
        let token = micToken
        Task { [weak self] in
            // Dropped if anything stopped or restarted the microphone since, or if the
            // message box has it: this recorder never starts under another dictation.
            guard let self, self.micToken == token, self.isOn, !self.paused,
                  !Dictation.othersListening(besides: self.dictation) else { return }
            await self.dictation.start(walkMode: true)
        }
    }

    private func listen() {
        let now = Date()
        // A card arrived while waiting: a short sound, then it is read.
        if awaiting == nil, queue.current == nil, queue.advance() != nil {
            announcedEmpty = false
            _ = queue.takeArrivals()
            AudioServicesPlaySystemSound(1113)
            if let card = queue.current { read(card, after: .listen) }
            return
        }
        // A decision comes only from the recognizer's final result, and only if the
        // whole of it is one command. Never from a partial, an error or a longer sentence;
        // and the recognizer is left to finish by itself (no cut at a pause).
        if let final = dictation.finalTranscript {
            dictation.discardHeard()
            lastActivity = now
            let command = InboxWalkCommand.parse(final)
            if let a = awaiting {
                awaiting = nil
                if command == .confirm { return submit(a.card, option: a.option, said: a.said) }
                return cancelAnswer()
            }
            if let command { return handle(command) }
            return startListening(fresh: false)
        }
        if let a = awaiting, let deadline = a.deadline, now >= deadline {
            awaiting = nil
            return cancelAnswer()
        }
        let partial = dictation.transcript
        if !partial.isEmpty, partial != heard {
            heard = partial
            lastActivity = now
        }
        if !dictation.isListening, dictation.state != .starting, now.timeIntervalSince(listenStartedAt) > 1 {
            if dictation.state == .denied || dictation.state == .unavailable {
                status = "Can't listen"
                return
            }
            // It ended (an error, its own time limit, or another dictation) without a
            // final answer: nothing was decided; listen again.
            return startListening(fresh: false)
        }
        if awaiting == nil, now.timeIntervalSince(lastActivity) >= Self.quietLimit {
            speak("I stopped listening after two minutes of quiet. I'll read the next card that arrives.", after: .sleep)
        }
    }

    /// Anything but "confirm", or no answer in time: nothing is sent, the card is read again.
    private func cancelAnswer() {
        guard let card = queue.current else { return startListening(fresh: false) }
        read(card, after: .listen, intro: "Cancelled.")
    }

    /// Stopped listening: a card that arrives wakes it.
    private func asleep() {
        guard !queue.takeArrivals().isEmpty else { return }
        announcedEmpty = false
        AudioServicesPlaySystemSound(1113)
        if queue.current == nil { queue.advance() }
        if let card = queue.current { read(card, after: .listen) } else { startListening(fresh: true) }
    }

    private func handle(_ command: InboxWalkCommand) {
        guard let card = queue.current else {
            if command == .stopWalking { speak("Walk mode off.", after: .shutdown) } else { startListening(fresh: false) }
            return
        }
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
        case .ask(let option, let said, let readback):
            awaiting = Awaiting(card: card, option: option, said: said, deadline: nil)
            speak(readback, after: .listen)
        case .send(let option, let said):
            submit(card, option: option, said: said)
        }
    }

    /// Sends the answer. It is not "done" until the daemon confirms it (see `confirm`).
    private func submit(_ card: WalkCard, option: String, said: String) {
        guard let machines, liveRequest(card) != nil else {
            queue.skip()
            return speak("That one changed. Moving on.", after: .pick)
        }
        sendFailed = false
        let sent = machines.connection(for: card.sessionId)
            .resolvePermission(session: card.sessionId, request: card.request ?? "", option: option,
                               failed: { [weak self] in self?.sendFailed = true })
        guard sent else { return speak("Your answer wasn't sent. The card is still here.", after: .listen) }
        sending = Sending(card: card, option: option, said: said, since: Date())
        phase = .confirming
        status = "Sending"
    }

    /// Waits for the daemon's word on an answer that was sent, and says what really happened.
    private func confirm() {
        guard let s = sending, let machines else { phase = .picking; return }
        let connection = machines.connection(for: s.card.sessionId)
        let timeline = connection.existingTimeline(for: s.card.sessionId)
        let stillOpen = timeline?.openPermissions.contains { $0.request == s.card.request } ?? true
        if stillOpen {
            guard sendFailed || Date().timeIntervalSince(s.since) > Self.confirmWindow else { return }
            // Let go of the in-flight answer, so a new try is not refused as "already sending".
            connection.abandonPermissionAnswer(session: s.card.sessionId, request: s.card.request ?? "")
            sending = nil
            sendFailed = false
            return speak("Your answer didn't go through. The card is still waiting.", after: .listen)
        }
        sending = nil
        let resolution = timeline?.items.lazy.compactMap { item -> (outcome: PermissionOutcome, by: Resolver)? in
            if case .permission(_, let p) = item, p.request == s.card.request { return p.resolution }
            return nil
        }.first
        queue.finish()
        let verdict = InboxWalkConfirm.verdict(resolution: resolution, sentOption: s.option,
                                               deviceId: connection.credentials?.deviceId, said: s.said)
        switch verdict {
        case .confirmed(let said), .other(let said): speak(said, after: .pick)
        case .pending: speak("That request was closed.", after: .pick)
        }
    }

    // MARK: The Inbox, as cards

    /// The card's request, if it is still open and a voice answer is allowed.
    private func liveRequest(_ card: WalkCard) -> String? {
        guard let machines, let request = card.request else { return nil }
        let connection = machines.connection(for: card.sessionId)
        guard let item = openItems(card.sessionId, connection).first(where: { $0.request == request }),
              canDecide(item, session: card.sessionId, connection: connection),
              WalkCardCheck.stillSafe(card, item) else { return nil }
        return request
    }

    private func openItems(_ session: String, _ connection: DaemonConnection) -> [PermissionItem] {
        (connection.existingTimeline(for: session)?.openPermissions ?? []).filter(\.isOpen)
    }

    private func canDecide(_ item: PermissionItem, session: String, connection: DaemonConnection) -> Bool {
        guard connection.state == .connected, let summary = connection.session(session), summary.shared,
              summary.acceptsPrompts, connection.existingTimeline(for: session)?.isLive == true,
              item.expiresAt.map({ $0 > Date() }) ?? true,
              !connection.isApproverOnlyForCurrentUser(tool: item.tool, cwd: summary.cwd),
              !connection.isSendingPermissionAnswer(session: session, request: item.request) else { return false }
        return true
    }

    /// What the Inbox shows as needing you, in its order and under its team filter:
    /// every open request of a session (not only the last), or the waiting reply.
    /// Decks, tasks, branches, jobs and the other kinds of card are left to the screen;
    /// they are only counted, and mentioned when nothing else is left.
    private func cards() -> [WalkCard] {
        guard let machines else { return [] }
        let projection = InboxProjection(
            machines: machines, cleared: InboxCleared.load(),
            hiddenDeckIds: UserDefaults.standard.string(forKey: HiddenDecks.key) ?? "", claimFilter: claimFilter)
        otherItems = projection.openDeckEntries.count + projection.openTaskEntries.count + machines.branchInbox.count
            + machines.jobInbox.count + machines.jobFileInbox.count
        var out: [WalkCard] = []
        for session in projection.items { out += cards(of: session, machines: machines) }
        return out
    }

    /// The cards of one session: each open request, or the reply it waits on.
    private func cards(of s: SessionSummary, machines: Machines) -> [WalkCard] {
        let connection = machines.connection(for: s.id)
        let open = openItems(s.id, connection)
        func build(_ item: PermissionItem?) -> WalkCard {
            let command = item.flatMap { i in
                ["command", "CommandLine", "Command"].lazy.compactMap { i.tool.input[$0]?.string }.first
            }
            return WalkCard.make(
                sessionId: s.id, updatedMs: s.updatedMs, agent: s.agent.displayName, repo: InboxLabel.primary(s),
                machine: machines.machineName(of: s.id), permission: item,
                title: item.map { displayTitle($0.tool, cwd: s.cwd) } ?? "", command: command,
                replyText: connection.existingTimeline(for: s.id)?.latestReply?.text,
                canDecide: item.map { canDecide($0, session: s.id, connection: connection) } ?? false)
        }
        return open.isEmpty ? [build(nil)] : open.map { build($0) }
    }
}

/// A last look before a spoken answer is sent: the request is still what was read.
enum WalkCardCheck {
    static func stillSafe(_ card: WalkCard, _ item: PermissionItem) -> Bool {
        guard card.request == item.request else { return false }
        guard card.kind == .approval else { return true }
        // The command must be the one that was read (and checked against the list).
        guard let read = card.spokenCommand,
              let raw = ["command", "CommandLine", "Command"].lazy.compactMap({ item.tool.input[$0]?.string }).first else {
            return false
        }
        let command = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        return command == read || (command.hasPrefix("cd ") && command.hasSuffix(" && " + read))
    }
}

// MARK: Focus

/// Whether a Focus is on, when the owner has let the app see it (asked once, when
/// walk mode is first turned on). Without that it never pauses on its own.
@MainActor
enum FocusGate {
    private static let askedKey = "walkInboxAskedFocus"

    static func askOnce() {
        guard !UserDefaults.standard.bool(forKey: askedKey) else { return }
        UserDefaults.standard.set(true, forKey: askedKey)
        INFocusStatusCenter.default.requestAuthorization { _ in }
    }

    static var isFocused: Bool {
        guard INFocusStatusCenter.default.authorizationStatus == .authorized else { return false }
        return INFocusStatusCenter.default.focusStatus.isFocused == true
    }
}
