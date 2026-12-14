import Foundation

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
    private var firstSequence: UInt64?
    private(set) var replayedOutcome: FollowUpDraft.Outcome?
    var activeStart: UInt64? { active?.start }

    mutating func record(_ event: Event, replyID: String?) {
        if firstSequence == nil { firstSequence = event.seq }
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
            let outcome = FollowUpDraft.Outcome(reason: reason)
            // If history starts mid-turn, this may be the draft's end. If a
            // later turn's start is present, its outcome belongs to that turn.
            if replayedOutcome == nil { replayedOutcome = active?.hasStartEvent == true ? .finished : outcome }
            finish(outcome)
        case .sessionEnded:
            if replayedOutcome == nil { replayedOutcome = .interrupted }
            finish(.interrupted)
        case .sessionStarted:
            finish(.interrupted)
        case .error(_, fatal: true):
            if replayedOutcome == nil { replayedOutcome = active?.hasStartEvent == true ? .finished : .failed }
            finish(.failed)
        default:
            break
        }
    }

    func completion(for draft: FollowUpDraft, caughtUpStatus: SessionStatus?) -> FollowUpDraft.Completion? {
        if let result = draft.ready ?? completed[draft.turnStart] { return result }
        let predatesHistory = firstSequence.map { draft.turnStart < $0 } ?? false
        if predatesHistory, let replayedOutcome {
            return .init(replyID: nil, outcome: replayedOutcome)
        }
        let matchingTurn = active.flatMap { $0.start == draft.turnStart ? $0 : nil }
        guard matchingTurn != nil || predatesHistory else { return nil }
        let outcome: FollowUpDraft.Outcome
        switch caughtUpStatus {
        case .waiting: outcome = .finished
        case .error: outcome = .failed
        case .done: outcome = .interrupted
        default: return nil
        }
        return .init(replyID: matchingTurn?.replyID, outcome: outcome)
    }

    private mutating func finish(_ outcome: FollowUpDraft.Outcome) {
        guard let active else { return }
        completed[active.start] = .init(replyID: active.replyID, outcome: outcome)
        self.active = nil
    }
}
