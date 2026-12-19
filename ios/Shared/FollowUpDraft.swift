import Foundation

/// An image, movie or file waiting to go with the next message.
struct Attachment: Identifiable {
    enum Content {
        case data(Data)
        case movie(AttachmentMovie)
    }

    let id = UUID()
    let name: String
    let content: Content
    let isImage: Bool
    let duration: Double?

    init(name: String, data: Data, isImage: Bool) {
        self.name = name
        content = .data(data)
        self.isImage = isImage
        duration = nil
    }

    init(name: String, movie: AttachmentMovie, duration: Double?) {
        self.name = name
        content = .movie(movie)
        isImage = false
        self.duration = duration
    }

    static func isVideo(_ name: String) -> Bool {
        ["mp4", "mov"].contains((name as NSString).pathExtension.lowercased())
    }
}

/// Keep the temporary file alive while a draft or upload still owns the movie.
final class AttachmentMovie: Sendable {
    let url: URL
    private let directory: URL

    init(fileExtension: String) throws {
        directory = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString)
        url = directory.appending(path: "video").appendingPathExtension(fileExtension)
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: false)
    }

    deinit { try? FileManager.default.removeItem(at: directory) }
}

struct FollowUpDraft: Codable, Equatable {
    let text: String
    let turnStart: UInt64
    let attachmentPaths: [String]
    var ready: Completion? = nil

    private enum CodingKeys: String, CodingKey {
        case text, turnStart, attachmentPaths, ready
    }

    init(text: String, turnStart: UInt64, attachmentPaths: [String] = [], ready: Completion? = nil) {
        self.text = text
        self.turnStart = turnStart
        self.attachmentPaths = attachmentPaths
        self.ready = ready
    }

    init(from decoder: Decoder) throws {
        let values = try decoder.container(keyedBy: CodingKeys.self)
        self.init(text: try values.decode(String.self, forKey: .text),
                  turnStart: try values.decode(UInt64.self, forKey: .turnStart),
                  attachmentPaths: try values.decodeIfPresent([String].self, forKey: .attachmentPaths) ?? [],
                  ready: try values.decodeIfPresent(Completion.self, forKey: .ready))
    }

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
        AttachedFiles.compose(QuoteReply.compose(excerpt: quote, text: text), paths: attachmentPaths)
    }

    func editing(existingText: String) -> String {
        guard !text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else { return existingText }
        return existingText.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
            ? text : existingText + "\n\n" + text
    }
}

/// How attachments ride along in a message: their paths on the Mac, after the text.
enum AttachedFiles {
    static let marker = "Attached (saved on this Mac):"

    static func compose(_ text: String, paths: [String]) -> String {
        guard !paths.isEmpty else { return text }
        let t = text.trimmingCharacters(in: .whitespacesAndNewlines)
        let list = paths.map { "- \($0)" }.joined(separator: "\n")
        return (t.isEmpty ? "" : t + "\n\n") + marker + "\n" + list
    }

    static func split(_ message: String) -> (text: String, paths: [String], files: [String])? {
        guard let markerRange = message.range(of: marker + "\n", options: .backwards),
              markerRange.lowerBound == message.startIndex
                  || message[..<markerRange.lowerBound].hasSuffix("\n\n") else { return nil }
        let lines = message[markerRange.upperBound...].split(separator: "\n")
        guard !lines.isEmpty, lines.allSatisfy({ $0.hasPrefix("- ") && $0.count > 2 }) else { return nil }
        let text = message[..<markerRange.lowerBound].trimmingCharacters(in: .whitespacesAndNewlines)
        let paths = lines.map { String($0.dropFirst(2)) }
        return (text, paths, paths.map(displayName))
    }

    static func displayName(_ path: String) -> String {
        let name = (path as NSString).lastPathComponent
        // "20261125-223812-photo-1.jpg" → "photo-1.jpg"
        if let m = name.range(of: #"^\d{8}-\d{6}-"#, options: .regularExpression) { return String(name[m.upperBound...]) }
        return name
    }
}
