import SwiftUI

/// Shown once after a Mac was quiet: which of its working agents resumed and which died.
struct QuietCard: View {
    let report: QuietReport
    let connection: DaemonConnection
    let open: (String) -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: Theme.Spacing.sm) {
            HStack(alignment: .top) {
                VStack(alignment: .leading, spacing: 3) {
                    Text("\(report.host) went quiet").font(.headline)
                    Text("From \(time(report.quietSinceMs)) to \(time(report.backMs))")
                        .font(.caption)
                        .foregroundStyle(Theme.textSecondary)
                }
                Spacer(minLength: Theme.Spacing.sm)
                Button {
                    connection.dismissQuietReport()
                } label: {
                    Image(systemName: "xmark")
                        .font(.caption.weight(.semibold))
                        .frame(minWidth: 32, minHeight: 28)
                        .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .foregroundStyle(Theme.textSecondary)
                .accessibilityLabel("Dismiss")
            }
            ForEach(report.agents) { agent in
                Button {
                    open(agent.session)
                } label: {
                    HStack(spacing: Theme.Spacing.sm) {
                        Image(systemName: agent.resumed ? "checkmark.circle" : "xmark.octagon")
                            .foregroundStyle(agent.resumed ? Theme.textSecondary : Theme.error)
                        Text(name(agent)).font(.callout).lineLimit(1)
                        Spacer(minLength: Theme.Spacing.sm)
                        Text(agent.resumed ? "Resumed" : "Died")
                            .font(.caption)
                            .foregroundStyle(agent.resumed ? Theme.textSecondary : Theme.error)
                    }
                    .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .disabled(connection.session(agent.session) == nil)
            }
        }
        .padding(Theme.Spacing.lg)
        .frame(maxWidth: .infinity, alignment: .leading)
        .styrmanCard()
    }

    private func name(_ agent: QuietReport.Agent) -> String {
        let session = connection.session(agent.session)
        return "\(agent.agent.displayName) · \(session?.name ?? agent.title ?? agent.repo)"
    }

    private func time(_ ms: UInt64) -> String {
        let date = Date(timeIntervalSince1970: Double(ms) / 1000)
        return date.formatted(date: Calendar.current.isDateInToday(date) ? .omitted : .abbreviated, time: .shortened)
    }
}
