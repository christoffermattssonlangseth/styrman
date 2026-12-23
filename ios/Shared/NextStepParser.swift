import Foundation

enum NextSteps {
    static let maxItems = 3
    static let maxItemLength = 120

    /// Splits an optional trailing `Next:` bullet list from `text`.
    /// Returns `(text, [])` if there is no valid trailing `Next:` block.
    static func split(_ text: String) -> (body: String, steps: [String]) {
        let lines = text.split(separator: "\n", omittingEmptySubsequences: false)
        var i = lines.count - 1

        // Skip trailing blank lines.
        while i >= 0 && trimmedLine(lines[i]).isEmpty {
            i -= 1
        }
        guard i >= 0 else { return (text, []) }

        var reversedSteps: [String] = []

        // Collect trailing bullet lines (allowing blank lines between items).
        while i >= 0 {
            let line = trimmedLine(lines[i])
            if line.isEmpty {
                i -= 1
                continue
            }
            if let item = parseBullet(line) {
                if item.isEmpty || item.count > maxItemLength {
                    return (text, [])
                }
                reversedSteps.append(item)
                if reversedSteps.count > maxItems {
                    return (text, [])
                }
                i -= 1
                continue
            }
            // First non-blank, non-bullet line above the bullets must be the Next: header.
            guard isHeader(line), !reversedSteps.isEmpty else {
                return (text, [])
            }
            let bodyLines = lines[0..<i]
            let body = trimTrailingBlankLines(bodyLines).joined(separator: "\n")
            return (body, reversedSteps.reversed())
        }

        return (text, [])
    }

    /// What to show of a reply as text. Prose before a valid `Next:` list stays and the
    /// list is left to the buttons. A reply that is only the list shows nothing while the
    /// buttons are there (they say it); once they are gone (expired, or one was sent) the
    /// original list returns as plain text, the chosen item marked. nil: show nothing.
    static func shownText(raw: String, buttonsShown: Bool, chosen: String? = nil) -> String? {
        let parsed = split(raw)
        if parsed.steps.isEmpty { return raw }
        if !parsed.body.isEmpty { return parsed.body }
        return buttonsShown ? nil : marking(chosen, in: raw)
    }

    /// `raw` with the bullet that reads `chosen` prefixed by a check mark.
    static func marking(_ chosen: String?, in raw: String) -> String {
        guard let chosen else { return raw }
        var done = false
        return raw.split(separator: "\n", omittingEmptySubsequences: false).map { line -> String in
            let text = trimmedLine(line)
            guard !done, let item = parseBullet(text), item == chosen else { return String(line) }
            done = true
            let indent = line.prefix { $0 == " " || $0 == "\t" }
            return "\(indent)\(text.dropLast(item.count))✓ \(item)"
        }.joined(separator: "\n")
    }

    private static func trimmedLine(_ line: Substring) -> String {
        var s = String(line)
        if s.hasSuffix("\r") { s.removeLast() }
        return s.trimmingCharacters(in: .whitespaces)
    }

    private static func trimTrailingBlankLines(_ lines: ArraySlice<Substring>) -> ArraySlice<Substring> {
        var end = lines.endIndex
        while end > lines.startIndex && trimmedLine(lines[end - 1]).isEmpty {
            end -= 1
        }
        return lines[lines.startIndex..<end]
    }

    /// Matches `Next:` (case-insensitive) with optional markdown heading (`#`) and
    /// bold/italic (`*`, `_`) markers, e.g. `Next:`, `**Next:**`, `### **Next**:`.
    private static func isHeader(_ line: String) -> Bool {
        var s = line
        while s.hasPrefix("#") {
            s.removeFirst()
        }
        s = s.trimmingCharacters(in: .whitespaces)
        // Strip markdown emphasis markers while rejecting anything else.
        let stripped = s.filter { $0 != "*" && $0 != "_" }
            .trimmingCharacters(in: .whitespaces)
        return stripped.lowercased() == "next:"
    }

    /// Parses `- item`, `* item`, `• item`, or `1. item` / `1) item`.
    private static func parseBullet(_ line: String) -> String? {
        if let rest = stripUnorderedBullet(line) {
            return rest.trimmingCharacters(in: .whitespaces)
        }
        if let rest = stripOrderedBullet(line) {
            return rest.trimmingCharacters(in: .whitespaces)
        }
        return nil
    }

    private static func stripUnorderedBullet(_ line: String) -> Substring? {
        guard let first = line.first, first == "-" || first == "*" || first == "•" else {
            return nil
        }
        let after = line.dropFirst()
        guard let sep = after.first, sep == " " || sep == "\t" else {
            return nil
        }
        return after.dropFirst()
    }

    private static func stripOrderedBullet(_ line: String) -> Substring? {
        var idx = line.startIndex
        while idx < line.endIndex, line[idx].isASCII, line[idx].isNumber {
            idx = line.index(after: idx)
        }
        guard idx > line.startIndex, idx < line.endIndex else { return nil }
        let punct = line[idx]
        guard punct == "." || punct == ")" else { return nil }
        let afterPunct = line.index(after: idx)
        guard afterPunct < line.endIndex, line[afterPunct] == " " || line[afterPunct] == "\t" else {
            return nil
        }
        return line[line.index(after: afterPunct)...]
    }
}
