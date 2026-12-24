// The goal report as one card: outcome, bullets, checks and cost, before and
// after pictures, and the one decision as buttons.

import SwiftUI
#if !canImport(UIKit)
import AppKit
#endif

struct GoalReportCard: View {
    let item: GoalReportItem
    let sessionId: String
    let agent: AgentKind

    private var report: GoalReport { item.report }

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            Label("Goal report", systemImage: "flag.checkered")
                .font(.caption.weight(.semibold)).foregroundStyle(Theme.textSecondary)
            Text(report.outcome)
                .font(.headline).foregroundStyle(Theme.textPrimary)
                .fixedSize(horizontal: false, vertical: true)
            ForEach(Array(report.bullets.enumerated()), id: \.offset) { _, bullet in
                HStack(alignment: .firstTextBaseline, spacing: 6) {
                    Text("•").foregroundStyle(Theme.textSecondary)
                    Text(bullet).foregroundStyle(Theme.textPrimary)
                        .fixedSize(horizontal: false, vertical: true)
                }
                .font(.subheadline)
            }
            facts
            if report.before != nil || report.after != nil {
                HStack(alignment: .top, spacing: 8) {
                    if let before = report.before {
                        GoalReportPicture(file: before.shared("Before"), sessionId: sessionId)
                    }
                    if let after = report.after {
                        GoalReportPicture(file: after.shared("After"), sessionId: sessionId)
                    }
                }
            }
            if let decision = report.decision {
                Text(decision)
                    .font(.subheadline.weight(.medium)).foregroundStyle(Theme.textPrimary)
                    .fixedSize(horizontal: false, vertical: true)
                if item.offersChoices {
                    GoalReportChoices(report: report, sessionId: sessionId, agent: agent)
                } else if let answer = item.answer {
                    Label("Answered: \(answer)", systemImage: "checkmark")
                        .font(.footnote).foregroundStyle(Theme.textSecondary)
                } else if item.closed {
                    Label("The goal changed since this report", systemImage: "slash.circle")
                        .font(.footnote).foregroundStyle(Theme.textSecondary)
                }
            }
        }
        .padding(12)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(Theme.surface, in: RoundedRectangle(cornerRadius: 14, style: .continuous))
        .overlay(RoundedRectangle(cornerRadius: 14, style: .continuous).strokeBorder(Theme.hairline))
        .accessibilityIdentifier("goal-report")
    }

    private var facts: some View {
        VStack(alignment: .leading, spacing: 2) {
            if let checks = report.checks {
                Label("Checks: \(checks.summary)",
                      systemImage: checks.isBad ? "xmark.circle" : checks.isRunning ? "hourglass" : "checkmark.circle")
                    .foregroundStyle(checks.isBad ? AnyShapeStyle(.orange) : AnyShapeStyle(Theme.textSecondary))
            } else {
                Label("No checks ran", systemImage: "minus.circle")
                    .foregroundStyle(Theme.textSecondary)
            }
            if let removals = report.removals {
                Label(removals == 0 ? "No removals" : "Removals or hides to check: \(removals)",
                      systemImage: "minus.square")
                    .foregroundStyle(removals == 0 ? AnyShapeStyle(Theme.textSecondary) : AnyShapeStyle(.orange))
            }
            if let cost = report.costLine {
                Label("Cost: \(cost)", systemImage: "dollarsign.circle")
                    .foregroundStyle(Theme.textSecondary)
            }
        }
        .font(.footnote)
    }
}

/// The decision's buttons. A view of its own, so only an open decision follows
/// the session's state. The Mac takes the choice once and sends it as your message.
private struct GoalReportChoices: View {
    @Environment(DaemonConnection.self) private var connection: DaemonConnection?
    let report: GoalReport
    let sessionId: String
    let agent: AgentKind
    @State private var sent = false

    var body: some View {
        let refusal = connection?.goalReportErrors[report.reportId]
        VStack(alignment: .leading, spacing: 4) {
            if let refusal {
                Text(refusal).font(.footnote).foregroundStyle(.orange)
                    .fixedSize(horizontal: false, vertical: true)
            }
            if sent && refusal == nil {
                Label("Sent", systemImage: "checkmark").font(.footnote).foregroundStyle(Theme.textSecondary)
            } else if connection?.session(sessionId)?.acceptsPrompts == true {
                NextStepsBar(steps: report.choices, agent: agent) { choice in
                    guard let connection else { return }
                    sent = true
                    connection.answerGoalReport(session: sessionId, reportId: report.reportId, choice: choice) {
                        sent = false
                    }
                }
            }
        }
    }
}

private struct GoalReportPicture: View {
    let file: SharedFile
    let sessionId: String

    var body: some View {
        #if canImport(UIKit)
        SharedFileRow(file: file, sessionId: sessionId)
        #else
        MacReportPicture(file: file, sessionId: sessionId)
        #endif
    }
}

#if !canImport(UIKit)
private struct MacReportPicture: View {
    @Environment(DaemonConnection.self) private var connection: DaemonConnection?
    let file: SharedFile
    let sessionId: String
    @State private var image: NSImage?
    @State private var failed: String?

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            if let image {
                Image(nsImage: image)
                    .resizable().scaledToFit()
                    .frame(maxHeight: 280)
                    .clipShape(RoundedRectangle(cornerRadius: 10, style: .continuous))
            } else if failed == nil {
                ProgressView().controlSize(.small).frame(maxWidth: .infinity, minHeight: 80)
            }
            Text(failed ?? file.caption ?? file.name)
                .font(.footnote).foregroundStyle(Theme.textSecondary)
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .task(id: file.file) {
            guard let connection else { return }
            do {
                image = NSImage(data: try await connection.sharedFile(session: sessionId, file: file.file))
                if image == nil { failed = "Couldn't show this image." }
            } catch {
                failed = error.localizedDescription
            }
        }
    }
}
#endif
