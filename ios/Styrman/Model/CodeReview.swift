// A review of a session's changes, as on a pull request: comments on diff lines,
// kept on the device per session until they go to the agent as one message.

import Foundation

/// One line a comment quotes, as the diff showed it.
struct ReviewLine: Codable, Hashable, Sendable {
    enum Kind: String, Codable, Sendable { case added, removed, context }
    var kind: Kind
    var text: String
    /// Line numbers in the old and new file, when the diff has them.
    var old: Int?
    var new: Int?
}

/// A comment on one line, or on a run of lines, of one file.
struct ReviewComment: Codable, Identifiable, Hashable, Sendable {
    var id = UUID()
    var path: String
    /// The commented lines, in diff order (at least one).
    var lines: [ReviewLine]
    var text: String

    init(id: UUID = UUID(), path: String, lines: [ReviewLine], text: String) {
        self.id = id
        self.path = path
        self.lines = lines
        self.text = text
    }

    /// The line it hangs under in the diff.
    var anchor: ReviewLine? { lines.last }

    /// Where it is, for the agent: "line 41", "lines 41–43", "removed line 12" (the
    /// old file's numbering, as the line is gone from the new one).
    var lineRef: String? {
        let news = lines.compactMap(\.new)
        if let a = news.min(), let b = news.max() {
            return a == b ? "line \(a)" : "lines \(a)–\(b)"
        }
        let olds = lines.compactMap(\.old)
        if let a = olds.min(), let b = olds.max() {
            return a == b ? "removed line \(a)" : "removed lines \(a)–\(b)"
        }
        return nil
    }

    /// "`src/upload.rs` line 41".
    var place: String { lineRef.map { "`\(path)` \($0)" } ?? "`\(path)`" }

    /// For sorting: the first line's number, new side first.
    fileprivate var sortLine: Int { lines.first.flatMap { $0.new ?? $0.old } ?? 0 }
}

/// What the review asks of the agent.
enum ReviewKind: String, Codable, CaseIterable, Sendable {
    case requestChanges, questions

    var title: String { self == .requestChanges ? "Request changes" : "Just questions" }
}

/// The review being written for one session.
struct ReviewDraft: Codable, Equatable, Sendable {
    var comments: [ReviewComment] = []
    var note = ""
    var kind: ReviewKind = .requestChanges

    var isEmpty: Bool { comments.isEmpty && note.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty }

    /// Add, change or (with empty text) delete a comment.
    mutating func set(_ text: String, path: String, lines: [ReviewLine], existing id: UUID? = nil) {
        let text = text.trimmingCharacters(in: .whitespacesAndNewlines)
        if let id, let i = comments.firstIndex(where: { $0.id == id }) {
            if text.isEmpty { comments.remove(at: i) } else { comments[i].text = text }
        } else if !text.isEmpty, !lines.isEmpty {
            comments.append(ReviewComment(path: path, lines: lines, text: text))
        }
    }

    /// Comments under this line of this file.
    func comments(on path: String, at line: ReviewLine) -> [ReviewComment] {
        comments.filter { $0.path == path && $0.anchor == line }
    }

    /// Drafts survive closing the sheet and restarting the app (until sent).
    static func load(session: String, defaults: UserDefaults = .standard) -> ReviewDraft {
        guard let data = defaults.data(forKey: key(session)),
              let draft = try? JSONDecoder().decode(ReviewDraft.self, from: data) else { return ReviewDraft() }
        return draft
    }

    func save(session: String, defaults: UserDefaults = .standard) {
        if isEmpty && kind == .requestChanges {
            defaults.removeObject(forKey: Self.key(session))
        } else if let data = try? JSONEncoder().encode(self) {
            defaults.set(data, forKey: Self.key(session))
        }
    }

    static func key(_ session: String) -> String { "reviewDraft.\(session)" }
}

/// A review as the one message the agent gets (Markdown the timeline renders).
enum ReviewMessage {
    static let marker = "**Code review: "
    /// Longest quoted code line, and most quoted lines per comment.
    static let maxLineLength = 200
    static let maxQuotedLines = 12

    static func compose(_ draft: ReviewDraft) -> String {
        let comments = sorted(draft.comments)
        let files = Set(comments.map(\.path)).count
        var out = marker + (draft.kind == .requestChanges ? "changes requested**" : "questions**")
        if !comments.isEmpty {
            out += " · \(comments.count) comment\(comments.count == 1 ? "" : "s")"
            out += " on \(files) file\(files == 1 ? "" : "s")"
        }
        out += "\n\n"
        switch draft.kind {
        case .requestChanges:
            out += "Please address each comment below, then tell me briefly what you changed."
        case .questions:
            out += "Please answer the questions below. Don't change any code yet."
        }
        if !comments.isEmpty {
            out += " Line numbers are the new file's; \"removed\" lines use the old file's numbers."
        }
        let note = draft.note.trimmingCharacters(in: .whitespacesAndNewlines)
        if !note.isEmpty { out += "\n\nOverall: \(note)" }
        for (i, c) in comments.enumerated() {
            out += "\n\n**\(i + 1). \(c.place)**\n"
            out += quote(c.lines)
            out += "\n" + c.text.trimmingCharacters(in: .whitespacesAndNewlines)
        }
        return out
    }

    /// Whether a user message is a review sent from Styrman (it reads as Markdown).
    static func isReview(_ text: String) -> Bool { text.hasPrefix(marker) }

    /// Files in the order first commented, lines in order within each file.
    static func sorted(_ comments: [ReviewComment]) -> [ReviewComment] {
        var order: [String: Int] = [:]
        for c in comments where order[c.path] == nil { order[c.path] = order.count }
        return comments.enumerated().sorted { a, b in
            let (pa, pb) = (order[a.element.path]!, order[b.element.path]!)
            if pa != pb { return pa < pb }
            if a.element.sortLine != b.element.sortLine { return a.element.sortLine < b.element.sortLine }
            return a.offset < b.offset
        }.map(\.element)
    }

    /// The lines in a diff fence, each with its +/-/space marker (so a quoted line
    /// can't close the fence, and the agent sees what was added or removed).
    /// Indentation they all share is dropped, to read on a phone.
    private static func quote(_ lines: [ReviewLine]) -> String {
        let shown = lines.prefix(maxQuotedLines)
        let indent = shown.filter { !$0.text.allSatisfy(\.isWhitespace) }
            .map { $0.text.prefix { $0 == " " || $0 == "\t" }.count }.min() ?? 0
        var body = shown.map { l -> String in
            let mark = l.kind == .added ? "+" : l.kind == .removed ? "-" : " "
            let full = l.text.dropFirst(min(indent, l.text.count))
            let text = full.count > maxLineLength ? full.prefix(maxLineLength) + "…" : full
            return mark + text
        }
        if lines.count > maxQuotedLines { body.append(" … (\(lines.count - maxQuotedLines) more lines)") }
        return "```diff\n" + body.joined(separator: "\n") + "\n```"
    }
}
