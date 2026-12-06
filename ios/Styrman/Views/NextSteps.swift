// NextSteps: parses an optional trailing "Next:" list of 1–3 choices from an
// agent's answer and renders them as calm, tappable capsule buttons that send
// the chosen step as the user's reply.

import SwiftUI

extension EnvironmentValues {
    /// Session id for replies rendered via wrappers (like TerminalReplyRow) that
    /// don't pass it explicitly.
    @Entry var replySessionId: String = ""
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
