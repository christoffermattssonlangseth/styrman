// QuickPrompt: the saved list of prompts the quick-prompt menu sends with a tap
// (composer, Inbox and brief replies). App-wide, kept in @AppStorage as JSON.

import Foundation

enum QuickPrompt {
    /// Old single-prompt key. Only read, once, to migrate it into the list.
    static let key = "quickPrompt"
    static let defaultValue = "All good?"
    /// @AppStorage key of the JSON-encoded [String] list ("" until first saved).
    static let listKey = "quickPrompts"
    static let defaults = ["All good?", "Continue", "Summarize where you are"]

    /// What an edit saves: the trimmed text, or the old value when the edit is empty.
    static func edited(_ new: String, keeping old: String) -> String {
        let t = new.trimmingCharacters(in: .whitespacesAndNewlines)
        return t.isEmpty ? old : t
    }

    /// Trim, drop empty and duplicate entries (first wins); never empty (falls back to the defaults).
    static func cleaned(_ list: [String]) -> [String] {
        var seen = Set<String>()
        var out: [String] = []
        for item in list {
            let t = item.trimmingCharacters(in: .whitespacesAndNewlines)
            if !t.isEmpty, seen.insert(t).inserted { out.append(t) }
        }
        return out.isEmpty ? defaults : out
    }

    /// The list to show. `stored` is the listKey JSON; `legacy` the old single prompt.
    static func list(stored: String, legacy: String? = UserDefaults.standard.string(forKey: key)) -> [String] {
        if let data = stored.data(using: .utf8),
           let decoded = try? JSONDecoder().decode([String].self, from: data) {
            return cleaned(decoded)
        }
        let old = legacy?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
        if !old.isEmpty, old != defaultValue { return cleaned([old] + defaults) }
        return defaults
    }

    static func encode(_ list: [String]) -> String {
        let data = (try? JSONEncoder().encode(cleaned(list))) ?? Data()
        return String(data: data, encoding: .utf8) ?? ""
    }

    /// The list with `text` appended (trimmed; unchanged when empty or already there).
    static func adding(_ text: String, to list: [String]) -> [String] {
        let t = text.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !t.isEmpty, !list.contains(t) else { return list }
        return list + [t]
    }
}
