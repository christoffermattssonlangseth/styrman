import Foundation
import UserNotifications

struct NotificationCard: Sendable {
    enum Kind: Equatable, Sendable { case turn, approval, question, update }

    let kind: Kind
    let session: String?
    let machine: String?
    let request: String?
    let turn: UInt64?
    let date: Date
    var repo: String
    var agent: String
    var status: String
    var text: String
    var incomplete: Bool
    var canReply: Bool
    var steps: [String]
    var allow: String?
    var always: String?
    var deny: String?
    var questions: [QuickAnswer.Question] = []

    /// The turn a notification's `request` reference (`turn-<seq>`) names.
    static func turn(of reference: String?) -> UInt64? {
        reference?.hasPrefix("turn-") == true ? reference.flatMap { UInt64($0.dropFirst(5)) } : nil
    }

    /// Whether a brief's next steps are the ones of notification turn `turn`.
    static func stepsBelong(to turn: UInt64?, brief: QuickAnswer.Brief) -> Bool {
        guard let turn, let briefTurn = brief.nextStepsTurn else { return false }
        return turn == briefTurn
    }

    init(category: String, title: String, body: String, info: [AnyHashable: Any], date: Date) {
        switch category {
        case "TURN", "TURN_FAILED", "TURN_REPLY": kind = .turn
        case let id where id.hasPrefix("TURN_STEPS_"): kind = .turn
        case "PERMISSION", "PERMISSION_ACT", "PERMISSION_ACT_ALWAYS": kind = .approval
        case "QUESTION": kind = .question
        default: kind = .update
        }
        session = info["session"] as? String
        machine = info["machine"] as? String
        let reference = info["request"] as? String
        request = kind == .turn ? nil : reference
        turn = kind == .turn ? Self.turn(of: reference) : nil
        self.date = date
        let header = title.components(separatedBy: " · ")
        agent = header.count > 1 ? header[0] : "Agent"
        repo = header.count > 1 ? header.dropFirst().joined(separator: " · ") : title
        text = body
        incomplete = kind != .update
        switch kind {
        case .turn: status = category == "TURN_FAILED" ? "Stopped with an error" : "Finished"
        case .approval: status = "Needs approval"
        case .question: status = "Asks a question"
        case .update: status = "Session shared"
        }
        canReply = category == "TURN_REPLY" || category.hasPrefix("TURN_STEPS_")
        steps = Array((info["steps"] as? [String] ?? []).prefix(3))
        allow = info["allow"] as? String
        deny = info["deny"] as? String
        always = nil
    }

    init(_ notification: UNNotification) {
        let content = notification.request.content
        self.init(category: content.categoryIdentifier, title: content.title,
                  body: content.body, info: content.userInfo, date: notification.date)
    }

    mutating func apply(_ brief: QuickAnswer.Brief) {
        repo = brief.repo
        agent = brief.agent
        guard kind == .turn else { return }
        canReply = brief.acceptsPrompts ?? canReply
        // Buttons only for the very turn this notification names, and only from a Mac that
        // checks the turn it is sent back with.
        let bound = Self.stepsBelong(to: turn, brief: brief)
        steps = bound ? Array((brief.nextSteps ?? steps).prefix(3)) : []
        if let answer = brief.answer, !answer.isEmpty {
            incomplete = brief.answerTruncated == true
            let split = NextSteps.split(answer)
            if canReply, !incomplete, !split.steps.isEmpty, bound {
                text = split.body
                steps = split.steps
            } else {
                text = answer
            }
        } else if let line = brief.line, !line.isEmpty, turn == nil {
            text = line
        }
    }

    mutating func apply(_ details: QuickAnswer.Details) {
        repo = details.repo
        agent = details.agent
        if kind == .question {
            questions = details.open ? details.questions ?? [] : []
            if let questions = details.questions, !questions.isEmpty {
                text = questions.map(\.question).joined(separator: "\n\n")
                incomplete = false
            }
        } else {
            text = details.text
            incomplete = false
            allow = details.open ? details.allowOnce?.id : nil
            always = details.open ? details.allowAlways?.id : nil
            deny = details.open ? details.deny?.id : nil
        }
        if !details.open { status = "Already answered or closed" }
    }

    struct Action: Equatable {
        enum Style: Equatable { case send, reject, text(String), open }
        let id: String
        let title: String
        let style: Style

        var systemAction: UNNotificationAction {
            switch style {
            case .text(let placeholder):
                UNTextInputNotificationAction(identifier: id, title: title, options: [.authenticationRequired],
                                              textInputButtonTitle: "Send", textInputPlaceholder: placeholder)
            case .open:
                UNNotificationAction(identifier: id, title: title, options: [.foreground])
            case .reject:
                UNNotificationAction(identifier: id, title: title, options: [.destructive])
            case .send:
                UNNotificationAction(identifier: id, title: title, options: [.authenticationRequired])
            }
        }
    }

    static let open = Action(id: "OPEN_SESSION", title: "Open in Styrman", style: .open)
    static let reply = Action(id: "REPLY", title: "Reply", style: .text("Message"))

    var oneTapQuestion: Bool { questions.count == 1 && questions.first?.multiSelect != true }

    func actions(question: Int = 0, ready: Bool = false) -> [Action] {
        switch kind {
        case .turn where canReply:
            return [Self.reply] + steps.enumerated().map {
                Action(id: "STEP_\($0.offset)", title: $0.element, style: .send)
            }
        case .approval:
            var actions: [Action] = []
            if allow != nil { actions.append(.init(id: "ALLOW", title: "Allow once", style: .send)) }
            if deny != nil { actions.append(.init(id: "DENY", title: "Deny", style: .reject)) }
            if always != nil { actions.append(.init(id: "ALWAYS", title: "Always allow", style: .send)) }
            if deny != nil { actions.append(.init(id: "DENY_REASON", title: "Deny and say why", style: .text("Reason"))) }
            return actions.isEmpty ? [Self.open] : actions
        case .question where questions.indices.contains(question):
            let freeText = Action(id: "QUESTION_TEXT", title: "Type an answer", style: .text("Your answer"))
            if oneTapQuestion {
                return [freeText] + questions[question].options.prefix(3).enumerated().map {
                    .init(id: "QUESTION_\($0.offset)", title: $0.element.label, style: .send)
                }
            }
            return ready ? [freeText, .init(id: "QUESTION_SEND", title: "Send answers", style: .send)] : [freeText]
        default:
            return [Self.open]
        }
    }

    static func answerOption(_ answers: [String: String]) -> String? {
        guard !answers.isEmpty,
              let data = try? JSONSerialization.data(withJSONObject: answers, options: [.sortedKeys]),
              let json = String(data: data, encoding: .utf8) else { return nil }
        return "answer:" + json
    }
}

enum NotificationActionResult: Equatable {
    case idle, sending, sent, answerUnconfirmed, allowed, denied, deniedWithoutReply, sentWithoutReply, unavailable, rejected(String)

    var message: String? {
        switch self {
        case .idle: nil
        case .sending: "Sending…"
        case .sent: "Sent ✓"
        case .answerUnconfirmed: "Answer sent · Unconfirmed"
        case .allowed: "Allowed"
        case .denied: "Denied"
        case .deniedWithoutReply: "Denied. Couldn't send the reason. Open the app to follow up."
        case .sentWithoutReply: "Answer sent · Unconfirmed. Couldn't send the reason. Open the app to follow up."
        case .unavailable: "Couldn't reach the Mac. Open the app to try again."
        case .rejected(let reason): reason
        }
    }

    static func failure(_ error: Error) -> Self {
        if case QuickAnswer.Failure.status(let code, let message) = error, code > 0 {
            return .rejected(message)
        }
        return .unavailable
    }
}
