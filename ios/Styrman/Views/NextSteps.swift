// NextSteps: parses an optional trailing "Next:" list of 1–3 choices from an
// agent's answer and renders them as calm, tappable capsule buttons that send
// the chosen step as the user's reply.

import SwiftUI

extension EnvironmentValues {
    /// Session id for replies rendered via wrappers (like TerminalReplyRow) that
    /// don't pass it explicitly.
    @Entry var replySessionId: String = ""
}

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

/// Wrapping row of calm next-step buttons styled in the agent's colour.
struct NextStepsBar: View {
    @Environment(\.terminalLook) private var terminal
    @Environment(\.terminalFont) private var terminalFont

    let steps: [String]
    let agent: AgentKind
    let onSelect: (String) -> Void

    var body: some View {
        let tint = Theme.color(for: agent)
        NextStepsFlowLayout(spacing: 8, lineSpacing: 8) {
            ForEach(Array(steps.enumerated()), id: \.offset) { _, step in
                Button {
                    onSelect(step)
                } label: {
                    if terminal {
                        HStack(alignment: .firstTextBaseline, spacing: 6) {
                            Text(TerminalLook.prompt(agent))
                                .foregroundStyle(tint)
                            Text(step)
                                .foregroundStyle(Theme.textPrimary)
                                .multilineTextAlignment(.leading)
                        }
                        .font(terminalFont)
                        .padding(.horizontal, 10)
                        .padding(.vertical, 6)
                        .background(Theme.codeFill, in: RoundedRectangle(cornerRadius: 6, style: .continuous))
                        .overlay(
                            RoundedRectangle(cornerRadius: 6, style: .continuous)
                                .strokeBorder(tint.opacity(0.45), lineWidth: 1)
                        )
                    } else {
                        Text(step)
                            .font(.footnote.weight(.medium))
                            .foregroundStyle(Theme.textPrimary)
                            .multilineTextAlignment(.leading)
                            .padding(.horizontal, 12)
                            .padding(.vertical, 7)
                            .background(tint.opacity(0.08), in: Capsule())
                            .overlay(
                                Capsule()
                                    .strokeBorder(tint.opacity(0.55), lineWidth: 1)
                            )
                    }
                }
                .buttonStyle(.plain)
                .accessibilityHint("Sends this reply to \(agent.displayName)")
            }
        }
    }
}

/// Simple left-to-right wrapping layout for next-step chips.
private struct NextStepsFlowLayout: Layout {
    var spacing: CGFloat = 8
    var lineSpacing: CGFloat = 8

    func sizeThatFits(proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) -> CGSize {
        let maxWidth = proposal.width ?? .infinity
        var x: CGFloat = 0
        var y: CGFloat = 0
        var rowHeight: CGFloat = 0
        var usedWidth: CGFloat = 0

        for subview in subviews {
            let size = subview.sizeThatFits(ProposedViewSize(width: maxWidth.isFinite ? maxWidth : nil, height: nil))
            if x > 0 && x + size.width > maxWidth {
                x = 0
                y += rowHeight + lineSpacing
                rowHeight = 0
            }
            usedWidth = max(usedWidth, x + size.width)
            rowHeight = max(rowHeight, size.height)
            x += size.width + spacing
        }

        return CGSize(width: usedWidth, height: y + rowHeight)
    }

    func placeSubviews(in bounds: CGRect, proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) {
        var x = bounds.minX
        var y = bounds.minY
        var rowHeight: CGFloat = 0
        let itemProposal = ProposedViewSize(width: bounds.width, height: nil)

        for subview in subviews {
            let size = subview.sizeThatFits(itemProposal)
            if x > bounds.minX && x + size.width > bounds.maxX {
                x = bounds.minX
                y += rowHeight + lineSpacing
                rowHeight = 0
            }
            subview.place(at: CGPoint(x: x, y: y), anchor: .topLeading, proposal: itemProposal)
            rowHeight = max(rowHeight, size.height)
            x += size.width + spacing
        }
    }
}
