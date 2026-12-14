import Foundation

struct FollowUpDraft: Codable, Equatable {
    let text: String
    let turnStart: UInt64
    var ready: Completion? = nil

    struct Completion: Codable, Equatable {
        let replyID: String?
        let outcome: Outcome
    }

    enum Outcome: String, Codable {
        case finished, failed, interrupted, maxSteps, refused

        init(reason: String) {
            self = switch reason {
            case "failed": .failed
            case "interrupted": .interrupted
            case "max_steps": .maxSteps
            case "refusal": .refused
            default: .finished
            }
        }

        var title: String {
            switch self {
            case .finished: "Follow-up ready"
            case .failed: "Follow-up ready · Turn failed"
            case .interrupted: "Follow-up ready · Turn interrupted"
            case .maxSteps: "Follow-up ready · Turn reached its step limit"
            case .refused: "Follow-up ready · Turn refused"
            }
        }
    }

    func message(quote: String?) -> String {
        QuoteReply.compose(excerpt: quote, text: text)
    }

    func editing(existingText: String) -> String {
        existingText.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
            ? text : existingText + "\n\n" + text
    }
}

/// Updated as the timeline is applied, including when history is replayed.
/// A saved draft looks up the end of its own turn even after later turns run.
struct FollowUpTurns {
    private struct Turn {
        let start: UInt64
        let hasStartEvent: Bool
        var awaitingHook: Bool
        var replyID: String? = nil
    }

    private var active: Turn?
    private var completed: [UInt64: FollowUpDraft.Completion] = [:]
    var activeStart: UInt64? { active?.start }

    mutating func record(_ event: Event, replyID: String?) {
        switch event.kind {
        case .turnStarted:
            // Prompt delivery can record a start before the agent's own hook does.
            if active?.awaitingHook == true, event.source == "hook" {
                active?.awaitingHook = false
                return
            }
            finish(.interrupted)
            active = Turn(start: event.seq, hasStartEvent: true, awaitingHook: event.source == "daemon")
        case .userMessage:
            if active?.hasStartEvent == true { return }
            finish(.interrupted)
            active = Turn(start: event.seq, hasStartEvent: false, awaitingHook: false)
        case .toolCall, .permissionRequested:
            if active == nil {
                active = Turn(start: event.seq, hasStartEvent: false, awaitingHook: false)
            }
            active?.awaitingHook = false
        case .assistantMessage:
            if let replyID { active?.replyID = replyID }
            active?.awaitingHook = false
        case .turnEnded(let reason, _):
            finish(.init(reason: reason))
        case .sessionEnded, .sessionStarted:
            finish(.interrupted)
        case .error(_, fatal: true):
            finish(.failed)
        default:
            break
        }
    }

    func completion(for draft: FollowUpDraft, caughtUpStatus: SessionStatus?) -> FollowUpDraft.Completion? {
        if let result = draft.ready ?? completed[draft.turnStart] { return result }
        guard let active, active.start == draft.turnStart else { return nil }
        let outcome: FollowUpDraft.Outcome
        switch caughtUpStatus {
        case .waiting: outcome = .finished
        case .error: outcome = .failed
        case .done: outcome = .interrupted
        default: return nil
        }
        return .init(replyID: active.replyID, outcome: outcome)
    }

    private mutating func finish(_ outcome: FollowUpDraft.Outcome) {
        guard let active else { return }
        completed[active.start] = .init(replyID: active.replyID, outcome: outcome)
        self.active = nil
    }
}
