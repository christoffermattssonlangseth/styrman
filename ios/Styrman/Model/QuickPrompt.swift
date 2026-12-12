// QuickPrompt: the one saved prompt the session composer sends with a tap
// ("All good?"). App-wide, kept in @AppStorage.

import Foundation

enum QuickPrompt {
    /// @AppStorage key.
    static let key = "quickPrompt"
    static let defaultValue = "All good?"

    /// What an edit saves: the trimmed text, or the old value when the edit is empty.
    static func edited(_ new: String, keeping old: String) -> String {
        let t = new.trimmingCharacters(in: .whitespacesAndNewlines)
        return t.isEmpty ? old : t
    }

    /// What a tap sends: the saved text, or the default when it is somehow empty.
    static func text(_ stored: String) -> String {
        edited(stored, keeping: defaultValue)
    }
}
