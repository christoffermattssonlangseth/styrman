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
