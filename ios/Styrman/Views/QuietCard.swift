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

/// After a crash of the Mac (or of Styrman): the sessions it interrupted, with
/// Resume (the same conversation in a new terminal) where that can work.
struct RecoveryCard: View {
    let report: RecoveryReport
    let connection: DaemonConnection
    let open: (String) -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: Theme.Spacing.sm) {
            HStack(alignment: .top) {
                VStack(alignment: .leading, spacing: 3) {
                    Text(report.headline).font(.headline)
                    Text(subtitle)
                        .font(.caption)
                        .foregroundStyle(Theme.textSecondary)
                }
                Spacer(minLength: Theme.Spacing.sm)
                Button {
                    connection.dismissRecovery()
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
            ForEach(report.sessions) { item in
                HStack(spacing: Theme.Spacing.sm) {
                    Button {
                        open(item.session)
                    } label: {
                        VStack(alignment: .leading, spacing: 2) {
                            Text(name(item)).font(.callout).lineLimit(1)
                            Text(detail(item))
                                .font(.caption)
                                .foregroundStyle(Theme.textSecondary)
                                .lineLimit(1)
                        }
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .contentShape(Rectangle())
                    }
                    .buttonStyle(.plain)
                    .disabled(connection.session(item.session) == nil)
                    trailing(item)
                }
            }
            if !report.work.isEmpty {
                Text(report.work.count == 1
                     ? "1 queued build was interrupted; it won't run again by itself."
                     : "\(report.work.count) queued builds were interrupted; they won't run again by themselves.")
                    .font(.caption)
                    .foregroundStyle(Theme.textSecondary)
            }
        }
        .padding(Theme.Spacing.lg)
        .frame(maxWidth: .infinity, alignment: .leading)
        .styrmanCard()
    }

    @ViewBuilder
    private func trailing(_ item: RecoveryReport.Session) -> some View {
        let live = connection.session(item.session).map { $0.inTerminalWrapper && $0.status != .done } ?? false
        // Listed as running, but it has ended since: the daemon decides on the tap.
        let endedSince = !item.agentGone && connection.session(item.session)?.status == .done
        if live {
            Text(item.agentGone ? "Resumed" : "Running")
                .font(.caption)
                .foregroundStyle(Theme.textSecondary)
        } else if item.canResume || endedSince {
            Button("Resume") { connection.resumeRecovered(item.session) }
                .buttonStyle(.bordered)
                .controlSize(.small)
                .accessibilityLabel("Resume \(name(item))")
        } else {
            Text(item.suggestion == "handoff" ? "Needs a handoff" : (item.agentGone ? "Nothing to resume" : "Running"))
                .font(.caption)
                .foregroundStyle(Theme.textSecondary)
        }
    }

    private var subtitle: String {
        let n = report.sessions.count
        let sessions = n == 1 ? "1 session was interrupted" : "\(n) sessions were interrupted"
        let lead = report.leadTold == nil ? "The next Lead gets the list." : "The Lead has the list."
        return "\(sessions) on \(report.host). \(lead)"
    }

    private func name(_ item: RecoveryReport.Session) -> String {
        let session = connection.session(item.session)
        let title = session?.name ?? item.name ?? item.branch ?? "session"
        return "\(item.agent.displayName) · \(title)\(item.lead ? " (Lead)" : "")"
    }

    private func detail(_ item: RecoveryReport.Session) -> String {
        var parts: [String] = []
        if let tree = item.worktree ?? item.repo {
            parts.append((tree as NSString).lastPathComponent)
        }
        if let branch = item.branch { parts.append(branch) }
        if let n = item.uncommitted, n > 0 { parts.append("\(n) uncommitted") }
        if let goal = item.goal { parts.append(goal) }
        return parts.joined(separator: " · ")
    }
}
