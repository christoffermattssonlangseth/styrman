import SwiftUI

/// A Markdown file: headings as headings, lists with bullets, the rest as a reply's
/// text is drawn (inline styles, code and tables).
struct MarkdownDocument: View {
    let text: String

    enum Block: Equatable {
        case heading(Int, String)
        case body(String)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: Theme.Spacing.md) {
            ForEach(Array(Self.blocks(text).enumerated()), id: \.offset) { _, block in
                switch block {
                case .heading(let level, let title):
                    Text((try? AttributedString(markdown: title)) ?? AttributedString(title))
                        .font(level == 1 ? .title.bold() : level == 2 ? .title2.bold() : .headline)
                        .foregroundStyle(Theme.textPrimary)
                        .padding(.top, level <= 2 ? Theme.Spacing.sm : 0)
                        .frame(maxWidth: .infinity, alignment: .leading)
                case .body(let body):
                    ReplyText(raw: body, selectable: true)
                }
            }
        }
    }

    /// Headings split the text; list markers become bullets. Code blocks are left alone.
    static func blocks(_ text: String) -> [Block] {
        var blocks: [Block] = []
        var lines: [String] = []
        var fenced = false
        func flush() {
            let body = lines.joined(separator: "\n").trimmingCharacters(in: .newlines)
            if !body.trimmingCharacters(in: .whitespaces).isEmpty { blocks.append(.body(body)) }
            lines = []
        }
        for line in text.components(separatedBy: "\n") {
            let trimmed = line.trimmingCharacters(in: .whitespaces)
            if trimmed.hasPrefix("```") { fenced.toggle() }
            if !fenced, trimmed.hasPrefix("#") {
                let level = trimmed.prefix { $0 == "#" }.count
                let rest = trimmed.dropFirst(level)
                if level <= 6, rest.first == " " {
                    flush()
                    blocks.append(.heading(level, rest.trimmingCharacters(in: .whitespaces)))
                    continue
                }
            }
            if !fenced, let m = line.firstMatch(of: /^(\s*)[-*+] (.*)$/) {
                lines.append("\(m.1)• \(m.2)")
            } else {
                lines.append(line)
            }
        }
        flush()
        return blocks
    }
}

