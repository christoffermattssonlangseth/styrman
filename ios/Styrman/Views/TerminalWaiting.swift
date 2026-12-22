// The safety net on the phone: when an agent waits in its terminal on something the
// app can't show as a card (a dialog no one taught Styrman), this card shows the
// screen's text and opens the terminal, whose keys answer it.

import SwiftUI

extension PermissionItem {
    /// A "waiting for you in the terminal" report rather than a menu with options.
    var isTerminalWait: Bool { tool.name == "terminal" }
}

struct TerminalWaitingCard: View {
    @Environment(DaemonConnection.self) private var connection
    let item: PermissionItem
    let sessionId: String
    let agent: AgentKind
    @State private var open = false

    private var screen: String { item.tool.input["screen"]?.string ?? "" }

    var body: some View {
        card.reportsShown(item.isOpen ? item.request : nil, session: sessionId, on: connection)
    }

    @ViewBuilder
    private var card: some View {
        let code = Theme.selected.isCode
        let radius = Theme.selected.radius(16)
        let title = item.isOpen ? "Waiting for you in the terminal" : "Was waiting in the terminal"
        return VStack(alignment: .leading, spacing: 10) {
            HStack(spacing: 6) {
                Image(systemName: "terminal.fill").font(.caption).foregroundStyle(Theme.attention)
                if !code {
                    Text(title)
                        .font(.subheadline.weight(.semibold))
                        .foregroundStyle(item.isOpen ? Theme.textPrimary : Theme.textSecondary)
                }
            }
            if item.isOpen {
                if !screen.isEmpty {
                    ScrollView {
                        Text(screen)
                            .font(.system(.caption, design: .monospaced))
                            .foregroundStyle(Theme.textSecondary)
                            .textSelection(.enabled)
                            .frame(maxWidth: .infinity, alignment: .leading)
                            .padding(10)
                    }
                    .frame(maxHeight: 140)
                    .background(Theme.codeFill, in: RoundedRectangle(cornerRadius: 10))
                }
                if item.options.contains(where: { $0.id.hasPrefix("key-") }) {
                    TerminalKeys(sessionId: sessionId, menuOnly: true)
                }
                Text("You can also type in the terminal.")
                    .font(.footnote).foregroundStyle(.secondary)
                Button { open = true } label: {
                    Label("Open terminal to answer", systemImage: "keyboard")
                        .font(.callout.weight(.semibold))
                        .frame(maxWidth: .infinity).padding(.vertical, 10)
                }
                .buttonStyle(.borderedProminent).buttonBorderShape(.capsule)
                if let decision = item.decision {
                    PermissionDecisionLine(decision: decision)
                }
            } else if let decision = item.decision {
                PermissionDecisionLine(decision: decision, warning: item.isDenied)
            } else if let text = item.resolutionText {
                Text(text).font(.footnote).foregroundStyle(.secondary)
            }
        }
        .padding(14)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(item.isOpen ? Theme.surface : Color.clear, in: RoundedRectangle(cornerRadius: radius, style: .continuous))
        .overlay(RoundedRectangle(cornerRadius: radius, style: .continuous).strokeBorder(code ? Theme.border : Theme.hairline))
        .overlay(alignment: .leading) {
            if item.isOpen {
                UnevenRoundedRectangle(topLeadingRadius: radius, bottomLeadingRadius: radius, style: .continuous)
                    .fill(Theme.attention).frame(width: 3)
            }
        }
        .clipShape(RoundedRectangle(cornerRadius: radius, style: .continuous))
        .overlay(alignment: .topLeading) {
            if code { CodeBorderTitle(title: title) }
        }
        .waitingSheet(isPresented: $open) { TerminalSheet(sessionId: sessionId, agent: agent) }
    }
}

/// Keys for the terminal view: enough to answer any menu or question.
struct TerminalKeys: View {
    @Environment(DaemonConnection.self) private var connection
    let sessionId: String

    var menuOnly = false

    private static let rows: [[(String, String)]] = [
        [("esc", "Esc"), ("tab", "Tab"), ("up", "↑"), ("down", "↓"), ("left", "←"), ("right", "→"), ("enter", "Enter")],
        [("1", "1"), ("2", "2"), ("3", "3"), ("4", "4"), ("5", "5"), ("space", "Space"), ("y", "y"), ("n", "n"), ("t", "t")],
        [("6", "6"), ("7", "7"), ("8", "8"), ("9", "9"), ("r", "r"), ("q", "q"), ("delete", "⌫")],
    ]

    var body: some View {
        let rows = menuOnly ? [Self.rows[0].filter { $0.0 != "tab" }] : Self.rows
        VStack(spacing: 8) {
            ForEach(Array(rows.enumerated()), id: \.offset) { _, row in
                HStack(spacing: 6) {
                    ForEach(row, id: \.0) { key, label in
                        Button { connection.pressKeys(sessionId, [key]) } label: {
                            Text(label)
                                .font(.system(.callout, design: .monospaced).weight(.medium))
                                .frame(maxWidth: .infinity, minHeight: 40)
                                .background(Color.white.opacity(key == "enter" ? 0.22 : 0.1),
                                            in: RoundedRectangle(cornerRadius: 8))
                        }
                        .buttonStyle(.plain)
                        .foregroundStyle(.white)
                        .accessibilityLabel(Self.spoken(key))
                    }
                }
            }
        }
        .padding(.horizontal, 8).padding(.vertical, 10)
        .background(Color(white: 0.12))
        .sensoryFeedback(.selection, trigger: connection.screens[sessionId]?.text)
    }

    private static func spoken(_ key: String) -> String {
        switch key {
        case "up": "Up arrow"
        case "down": "Down arrow"
        case "left": "Left arrow"
        case "right": "Right arrow"
        case "esc": "Escape"
        default: key.capitalized
        }
    }
}
