import Foundation
import Observation

enum QuoteReply {
    static func excerpt(from text: String) -> String? {
        let lines = text.split(omittingEmptySubsequences: false, whereSeparator: \.isNewline)
        let normalized = lines.joined(separator: "\n")
        let leadingTrimmed = normalized.drop(while: \.isWhitespace)
        let trailingCount = leadingTrimmed.reversed().prefix(while: \.isWhitespace).count
        let trimmed = leadingTrimmed.dropLast(trailingCount)
        guard !trimmed.isEmpty else { return nil }

        // Leave room for the ellipsis. The byte limit also bounds unusually large
        // graphemes, for example a letter followed by thousands of combining marks.
        let characterLimit = 600
        let byteLimit = 4096
        var bytes = 0
        for (index, start) in trimmed.indices.enumerated() {
            let end = trimmed.index(after: start)
            bytes += trimmed[start..<end].utf8.count
            let last = end == trimmed.endIndex
            if bytes > byteLimit - (last ? 0 : 3) || (!last && index + 1 == characterLimit) {
                return String(trimmed[..<start]) + "…"
            }
        }
        return String(trimmed)
    }

    static func compose(excerpt: String?, text: String) -> String {
        guard let excerpt else { return text }
        let block = excerpt.components(separatedBy: "\n").map { "> " + $0 }.joined(separator: "\n")
        let followUp = text.trimmingCharacters(in: .whitespacesAndNewlines)
        return followUp.isEmpty ? block : block + "\n\n" + followUp
    }

    static func selection(in text: String, ranges: [NSRange]) -> String? {
        let source = text as NSString
        let parts = ranges.compactMap { range -> String? in
            guard range.length > 0, range.location < source.length,
                  range.length <= source.length - range.location else { return nil }
            return source.substring(with: source.rangeOfComposedCharacterSequences(for: range))
        }
        return parts.isEmpty ? nil : parts.joined(separator: "\n")
    }
}

@MainActor
final class ComposerDrafts: Observable {
    static let standard = ComposerDrafts(defaults: .standard)

    private let defaults: UserDefaults?
    private var transientText: [String: String] = [:]
    private var quotes: [String: String] = [:]
    private var followUps: [String: FollowUpDraft] = [:]
    private let observation = ObservationRegistrar()
    private struct Editor {
        let id: UUID
        let text: () -> String
        let clear: (() -> Void)?
        let append: (String) -> String
    }
    private var editors: [String: [Editor]] = [:]
    private struct RecallRecovery: Codable {
        let id: UUID
        let editorID: UUID
        let text: String
    }
    private var transientRecoveries: [String: [RecallRecovery]] = [:]

    init(defaults: UserDefaults?) {
        self.defaults = defaults
    }

    func text(for session: String) -> String {
        let saved = defaults?.string(forKey: "draft.\(session)") ?? transientText[session] ?? ""
        return recoveries(for: session).reduce(saved) { draft, recovery in
            draft.contains(recovery.text) ? draft : Self.appending(recovery.text, to: draft)
        }
    }

    func saveText(_ text: String, for session: String) {
        let value = text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty ? nil : text
        if let defaults {
            defaults.set(value, forKey: "draft.\(session)")
        } else {
            transientText[session] = value
        }
    }

    func registerEditor(_ id: UUID, for session: String, text: @escaping () -> String, clear: (() -> Void)? = nil,
                        append: @escaping (String) -> String) {
        editors[session, default: []].removeAll { $0.id == id }
        editors[session, default: []].append(Editor(id: id, text: text, clear: clear, append: append))
        showRecoveredRecalls(for: session)
    }

    func clearText(ifUnchanged original: String, for session: String) {
        let open = editors[session] ?? []
        guard open.allSatisfy({ $0.text() == original }),
              !open.isEmpty || text(for: session) == original else { return }
        saveText("", for: session)
        for editor in open { editor.clear?() }
    }

    func unregisterEditor(_ id: UUID, for session: String) {
        editors[session]?.removeAll { $0.id == id }
        if editors[session]?.isEmpty == true { editors.removeValue(forKey: session) }
        showRecoveredRecalls(for: session)
    }

    @discardableResult
    func restoreRecalled(_ prompt: String, for session: String, editorID: UUID, recallID: UUID = UUID()) -> Bool {
        let receipt = "restoredPromptRecall.\(recallID)"
        if defaults?.bool(forKey: receipt) != true {
            #if os(iOS)
            let parts = AttachedFiles.split(prompt)
            let restoredText = parts?.text ?? prompt
            #else
            let restoredText = prompt
            #endif
            if !restoredText.isEmpty {
                if let editor = recallEditor(for: session, preferred: editorID) {
                    saveText(editor.append(restoredText), for: session)
                } else {
                    let pending = recoveries(for: session)
                    if !pending.contains(where: { $0.id == recallID }) {
                        let draft = Self.appending(restoredText, to: text(for: session))
                        let recovery = RecallRecovery(id: recallID, editorID: editorID, text: restoredText)
                        guard saveRecoveries(pending + [recovery], for: session) else { return false }
                        saveText(draft, for: session)
                    }
                }
            }
            #if os(iOS)
            if let parts { addAttachmentPaths(parts.paths, for: session) }
            #endif
            defaults?.set(true, forKey: receipt)
        }
        return defaults?.synchronize() ?? true
    }

    private func recallEditor(for session: String, preferred: UUID) -> Editor? {
        guard let open = editors[session] else { return nil }
        return open.first { $0.id == preferred } ?? (open.count == 1 ? open.first : nil)
    }

    private func recoveries(for session: String) -> [RecallRecovery] {
        guard let defaults else { return transientRecoveries[session] ?? [] }
        guard let data = defaults.data(forKey: "draftRecallRecovery.\(session)") else { return [] }
        return (try? JSONDecoder().decode([RecallRecovery].self, from: data)) ?? []
    }

    @discardableResult
    private func saveRecoveries(_ recoveries: [RecallRecovery], for session: String) -> Bool {
        guard let defaults else {
            transientRecoveries[session] = recoveries.isEmpty ? nil : recoveries
            return true
        }
        let key = "draftRecallRecovery.\(session)"
        if recoveries.isEmpty {
            defaults.removeObject(forKey: key)
        } else if let data = try? JSONEncoder().encode(recoveries) {
            defaults.set(data, forKey: key)
        } else {
            return false
        }
        return true
    }

    private func showRecoveredRecalls(for session: String) {
        let pending = recoveries(for: session)
        var waiting: [RecallRecovery] = []
        for recovery in pending {
            guard let editor = recallEditor(for: session, preferred: recovery.editorID) else {
                waiting.append(recovery)
                continue
            }
            let current = editor.text()
            let shown = current.contains(recovery.text) ? current : editor.append(recovery.text)
            saveText(shown, for: session)
        }
        // Keep the separate copy until a live editor has the text.
        if waiting.count != pending.count, defaults?.synchronize() != false {
            saveRecoveries(waiting, for: session)
        }
    }

    func forgetRestoredRecall(_ id: UUID) {
        defaults?.removeObject(forKey: "restoredPromptRecall.\(id)")
    }

    static func appending(_ prompt: String, to draft: String) -> String {
        if draft.isEmpty { return prompt }
        return draft + (draft.hasSuffix("\n") ? "" : "\n") + prompt
    }

    #if os(iOS)
    private var uploadedPaths: [String: [String]] = [:]
    private var localFiles: [String: [Attachment]] = [:]
    private var uploading: Set<String> = []
    private var preparingAttachments: Set<String> = []

    func attachmentPaths(for session: String) -> [String] {
        observation.access(self, keyPath: \.uploadedPaths)
        if let defaults { return defaults.stringArray(forKey: "draftAttachmentPaths.\(session)") ?? [] }
        return uploadedPaths[session] ?? []
    }

    func addAttachmentPaths(_ paths: [String], for session: String) {
        guard !paths.isEmpty else { return }
        let existing = attachmentPaths(for: session)
        var taken = Set(existing)
        saveAttachmentPaths(existing + paths.filter { taken.insert($0).inserted }, for: session)
    }

    func removeAttachmentPaths(_ paths: [String], for session: String) {
        guard !paths.isEmpty else { return }
        let removed = Set(paths)
        saveAttachmentPaths(attachmentPaths(for: session).filter { !removed.contains($0) }, for: session)
    }

    private func saveAttachmentPaths(_ paths: [String], for session: String) {
        observation.withMutation(of: self, keyPath: \.uploadedPaths) {
            if let defaults {
                defaults.set(paths.isEmpty ? nil : paths, forKey: "draftAttachmentPaths.\(session)")
            } else {
                uploadedPaths[session] = paths.isEmpty ? nil : paths
            }
        }
    }

    func localAttachments(for session: String) -> [Attachment] {
        observation.access(self, keyPath: \.localFiles)
        return localFiles[session] ?? []
    }

    func saveLocalAttachments(_ files: [Attachment], for session: String) {
        observation.withMutation(of: self, keyPath: \.localFiles) {
            localFiles[session] = files.isEmpty ? nil : files
        }
    }

    func isUploading(for session: String) -> Bool {
        observation.access(self, keyPath: \.uploading)
        return uploading.contains(session)
    }

    func setUploading(_ active: Bool, for session: String) {
        observation.withMutation(of: self, keyPath: \.uploading) {
            if active { uploading.insert(session) } else { uploading.remove(session) }
        }
    }

    func isPreparingAttachments(for session: String) -> Bool {
        observation.access(self, keyPath: \.preparingAttachments)
        return preparingAttachments.contains(session)
    }

    func setPreparingAttachments(_ active: Bool, for session: String) {
        observation.withMutation(of: self, keyPath: \.preparingAttachments) {
            if active { preparingAttachments.insert(session) } else { preparingAttachments.remove(session) }
        }
    }
    #endif

    func quote(for session: String) -> String? {
        observation.access(self, keyPath: \.quotes)
        if let defaults { return defaults.string(forKey: "draftQuote.\(session)") }
        return quotes[session]
    }

    func stageQuote(_ text: String, for session: String) {
        guard let excerpt = QuoteReply.excerpt(from: text) else { return }
        setQuote(excerpt, for: session)
    }

    func removeQuote(for session: String) {
        setQuote(nil, for: session)
    }

    func clearSentQuote(_ excerpt: String?, for session: String) {
        guard let excerpt, quote(for: session) == excerpt else { return }
        removeQuote(for: session)
    }

    func followUp(for session: String) -> FollowUpDraft? {
        observation.access(self, keyPath: \.followUps)
        guard let defaults else { return followUps[session] }
        guard let data = defaults.data(forKey: "draftFollowUp.\(session)") else { return nil }
        return try? PropertyListDecoder().decode(FollowUpDraft.self, from: data)
    }

    func saveFollowUp(_ draft: FollowUpDraft?, for session: String) {
        observation.withMutation(of: self, keyPath: \.followUps) {
            if let defaults {
                let key = "draftFollowUp.\(session)"
                if let draft {
                    if let data = try? PropertyListEncoder().encode(draft) { defaults.set(data, forKey: key) }
                } else {
                    defaults.removeObject(forKey: key)
                }
            } else {
                followUps[session] = draft
            }
        }
    }

    private func setQuote(_ excerpt: String?, for session: String) {
        observation.withMutation(of: self, keyPath: \.quotes) {
            if let defaults {
                defaults.set(excerpt, forKey: "draftQuote.\(session)")
            } else {
                quotes[session] = excerpt
            }
        }
    }
}
