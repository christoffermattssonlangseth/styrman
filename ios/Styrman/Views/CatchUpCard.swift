import SwiftUI

struct CatchUpCard: View {
    let summary: CatchUpSummary
    let connection: DaemonConnection
    let machine: String?
    let open: (String) -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: Theme.Spacing.sm) {
            HStack(alignment: .top) {
                VStack(alignment: .leading, spacing: 3) {
                    if !Theme.selected.isCode {
                        Text("While you were away · \(timeRange)")
                            .font(.headline)
                    }
                    if let machine, !machine.isEmpty {
                        Text(machine)
                            .font(.caption)
                            .foregroundStyle(Theme.textSecondary)
                    }
                }
                Spacer(minLength: Theme.Spacing.sm)
                Button {
                    connection.clearCatchUp()
                } label: {
                    Image(systemName: "xmark")
                        .font(.caption.weight(.semibold))
                        .frame(minWidth: 32, minHeight: 28)
                        .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .foregroundStyle(Theme.textSecondary)
                .accessibilityLabel("Dismiss catch-up summary")
            }
            ForEach(summary.inboxSections) { section in
                DisclosureGroup {
                    VStack(alignment: .leading, spacing: Theme.Spacing.sm) {
                        ForEach(section.rows) { row in
                            if let session = connection.session(row.session), session.shared {
                                Button {
                                    open(row.session)
                                } label: {
                                    rowLabel(row, session: session)
                                }
                                .buttonStyle(.plain)
                            }
                        }
                        if section.rows.count < section.count {
                            Text("Showing \(section.rows.count) of \(section.count)\(section.lowerBound ? "+" : "")")
                                .font(.caption)
                                .foregroundStyle(Theme.textSecondary)
                        }
                    }
                    .padding(.top, Theme.Spacing.sm)
                } label: {
                    Text(section.title)
                        .font(.subheadline)
                        .foregroundStyle(Theme.textPrimary)
                }
            }
        }
        .padding(Theme.Spacing.lg)
        .frame(maxWidth: .infinity, alignment: .leading)
        .styrmanCard(codeTitle: "While you were away · \(timeRange)")
    }

    private func rowLabel(_ row: CatchUpSummary.Row, session: SessionSummary) -> some View {
        HStack(spacing: Theme.Spacing.sm) {
            VStack(alignment: .leading, spacing: 3) {
                Text(row.title)
                    .font(.callout.weight(.medium))
                    .lineLimit(2)
                Text(session.name ?? session.repoName)
                    .font(.caption)
                    .lineLimit(1)
                    .foregroundStyle(Theme.textSecondary)
                if let since = row.sinceMs {
                    Text("\(row.detail) since \(time(since, relativeTo: summary.untilMs))")
                        .font(.caption)
                        .foregroundStyle(Theme.textSecondary)
                } else {
                    Text(row.detail)
                        .font(.caption)
                        .foregroundStyle(Theme.textSecondary)
                }
            }
            Spacer(minLength: 0)
            CodeWorkingBar(status: session.status, color: Theme.color(for: session.agent))
            Image(systemName: "chevron.right")
                .font(.caption2.weight(.semibold))
                .foregroundStyle(Theme.textSecondary)
                .accessibilityHidden(true)
        }
        .padding(.vertical, 4)
        .contentShape(Rectangle())
    }

    private var timeRange: String {
        "\(time(summary.sinceMs, relativeTo: summary.untilMs))–\(time(summary.untilMs, relativeTo: summary.sinceMs))"
    }

    private func time(_ ms: Int64, relativeTo otherMs: Int64) -> String {
        let date = Date(timeIntervalSince1970: Double(ms) / 1000)
        let other = Date(timeIntervalSince1970: Double(otherMs) / 1000)
        if Calendar.current.isDate(date, inSameDayAs: other) {
            return date.formatted(.dateTime.hour().minute())
        }
        return date.formatted(date: .abbreviated, time: .shortened)
    }
}
