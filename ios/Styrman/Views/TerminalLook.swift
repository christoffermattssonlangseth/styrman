// The conversation drawn the way the agents' own terminals draw it: monospaced, no
// bubbles, each CLI's markers (Claude's ❯ ● ⎿, Codex's › • └, agy's > ✦ ✓).

import SwiftUI

extension EnvironmentValues {
    /// The conversation is drawn as a terminal (Settings → Terminal look).
    @Entry var terminalLook = false
    /// Its text, at the size chosen in Settings.
    @Entry var terminalFont = TerminalLook.Size.standard.font
}

enum TerminalLook {
    static let key = "terminalLook"

    /// On unless turned off in Settings.
    static let defaultOn = true

    static let sizeKey = "terminalTextSize"

    /// The text sizes Settings offers, each following the system's text size.
    enum Size: String, CaseIterable, Identifiable {
        case smallest, small, medium, large
        var id: String { rawValue }

        /// The phone has less room: smaller text by default.
        static var standard: Size {
            #if targetEnvironment(macCatalyst)
            .large
            #else
            .small
            #endif
        }

        var label: String {
            switch self {
            case .smallest: "Smallest"
            case .small: "Small"
            case .medium: "Medium"
            case .large: "Large"
            }
        }

        var font: Font {
            let style: Font.TextStyle = switch self {
            case .smallest: .caption
            case .small: .footnote
            case .medium: .subheadline
            case .large: .callout
            }
            return .system(style, design: .monospaced)
        }
    }

    /// What the CLI puts before your message.
    static func prompt(_ agent: AgentKind) -> String {
        switch agent {
        case .claude: "❯"
        case .codex: "›"
        case .antigravity: ">"
        case .pty, .unknown: "$"
        }
    }

    /// What the CLI puts before its reply.
    static func reply(_ agent: AgentKind) -> String {
        switch agent {
        case .claude: "●"
        case .codex: "•"
        case .antigravity: "✦"
        case .pty, .unknown: "•"
        }
    }

    /// What it puts before a tool's result.
    static func result(_ agent: AgentKind) -> String {
        agent == .claude ? "⎿" : "└"
    }

    /// A tool call's line: `Bash(cargo test)` in Claude, `Ran cargo test` in Codex.
    static func toolLine(_ tool: ToolInfo, title: String, agent: AgentKind) -> (name: String, rest: String) {
        if agent == .claude {
            return (tool.name.isEmpty ? verb(tool.kind) : tool.name, "(\(title))")
        }
        return (verb(tool.kind), " \(title)")
    }

    private static func verb(_ kind: ToolKind) -> String {
        switch kind {
        case .execute: "Ran"
        case .read: "Read"
        case .edit: "Edited"
        case .delete: "Deleted"
        case .move: "Moved"
        case .search: "Searched"
        case .fetch: "Fetched"
        case .think: "Updated Plan"
        case .mcp, .other: "Called"
        }
    }

    /// The result's first line and how many more, as the CLIs fold it.
    static func summary(_ output: ToolOutput?) -> String? {
        switch output {
        case .text(let s, _):
            let lines = s.split(separator: "\n", omittingEmptySubsequences: true)
            guard let first = lines.first else { return nil }
            let more = lines.count - 1
            return more > 0 ? "\(first)\n… +\(more) line\(more == 1 ? "" : "s")" : String(first)
        case .diff(let path, _):
            return "Updated \((path as NSString).lastPathComponent)"
        case .json, nil:
            return nil
        }
    }
}

/// Your message, as the CLI echoes it: its prompt marker and the text, on a quiet band.
#if !os(macOS)
struct TerminalUserRow: View {
    @Environment(\.terminalFont) private var terminalFont
    let text: String
    let files: [String]?
    let fromPhone: Bool
    let agent: AgentKind

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            if let files, !files.isEmpty { AttachedFilesRow(files: files) }
            if !text.isEmpty {
                HStack(alignment: .firstTextBaseline, spacing: 8) {
                    Text(TerminalLook.prompt(agent)).foregroundStyle(Theme.color(for: agent))
                    Text(text).textSelection(.enabled).foregroundStyle(Theme.textPrimary)
                    Spacer(minLength: 0)
                    if fromPhone {
                        Image(systemName: "iphone").font(.caption2).foregroundStyle(.tertiary)
                            .accessibilityLabel("From the phone")
                    }
                }
                .font(terminalFont)
                .padding(.horizontal, 10).padding(.vertical, 8)
                .frame(maxWidth: .infinity, alignment: .leading)
                .background(Theme.codeFill, in: RoundedRectangle(cornerRadius: 4))
            }
        }
    }
}

/// The agent's reply after its marker.
struct TerminalReplyRow: View {
    @Environment(\.terminalFont) private var terminalFont
    let id: String
    let raw: String
    let agent: AgentKind
    let isLatest: Bool

    var body: some View {
        HStack(alignment: .firstTextBaseline, spacing: 8) {
            Text(TerminalLook.reply(agent)).font(terminalFont).foregroundStyle(Theme.textPrimary)
            ReplyView(id: id, raw: raw, agent: agent, isLatest: isLatest)
        }
    }
}

/// One tool call: its marker coloured by how it went, the call, and the result's
/// first line under it. Tap for the full command and output.
struct TerminalToolRow: View {
    @Environment(\.terminalFont) private var terminalFont
    let item: ToolItem
    let cwd: String?
    let agent: AgentKind
    @State private var open = false

    var body: some View {
        let title = displayTitle(item.tool, cwd: cwd)
        let line = TerminalLook.toolLine(item.tool, title: title, agent: agent)
        Button { open = true } label: {
            VStack(alignment: .leading, spacing: 2) {
                HStack(alignment: .firstTextBaseline, spacing: 8) {
                    marker
                    (Text(line.name).bold().foregroundStyle(Theme.textPrimary)
                     + Text(line.rest).foregroundStyle(Theme.textSecondary))
                        .lineLimit(2).truncationMode(.tail)
                    Spacer(minLength: 4)
                    if item.tool.kind == .edit, let diffs = FileDiff.from(item.tool) { DiffCounts(diffs: diffs) }
                }
                if let result = TerminalLook.summary(item.output) {
                    HStack(alignment: .firstTextBaseline, spacing: 8) {
                        Text("  \(TerminalLook.result(agent))").foregroundStyle(.tertiary)
                        Text(result).foregroundStyle(Theme.textSecondary).lineLimit(2)
                    }
                }
            }
            .font(terminalFont)
            .frame(maxWidth: .infinity, alignment: .leading)
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityHint("Shows the full command and its output")
        .waitingSheet(isPresented: $open) { ToolDetailView(item: item, title: title) }
    }

    @ViewBuilder private var marker: some View {
        let symbol = agent == .antigravity
            ? (item.status == .failed ? "✗" : item.status == .completed ? "✓" : "⊷")
            : TerminalLook.reply(agent)
        switch item.status {
        case .pending, .running:
            Text(symbol).foregroundStyle(.secondary)
                .phaseAnimator([1.0, 0.3]) { v, o in v.opacity(o) } animation: { _ in .easeInOut(duration: 0.6) }
        case .completed: Text(symbol).foregroundStyle(Theme.live)
        case .failed: Text(symbol).foregroundStyle(.red)
        }
    }
}

/// The text-first conversation: your messages and the agents' answers large, the work
/// between them folded into one line (see TextFirst.swift).
#endif

enum TextFirst {
    static let key = "textFirst"
    static let defaultOn = true
}
