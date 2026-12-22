import SwiftUI

/// Native macOS `.inspector` panel replacing phone sheets for running tasks, helpers, and session details.
struct MacInspectorView: View {
    @Environment(DaemonConnection.self) private var connection
    @Environment(MacAppState.self) private var appState
    let sessionId: String

    private var summary: SessionSummary? { connection.session(sessionId) }
    private var timeline: SessionTimeline { connection.timeline(for: sessionId) }
    private var briefLead: String {
        BriefModel.lead(for: sessionId, in: connection.sessionsForNavigation, briefs: connection.briefs)
    }

    var body: some View {
        List {
            if let s = summary {
                Section("Session") {
                    LabeledContent("Agent", value: s.agent.displayName)
                    LabeledContent("Status", value: Theme.label(for: s.status))
                    if let cost = s.tokenUsage?.estimateLabel {
                        LabeledContent("Cost", value: "\(cost) (estimated)")
                    }
                    if briefLead == sessionId, let brief = connection.briefs[sessionId] {
                        GoalSpendRow(brief: brief, connection: connection)
                    }
                    if !connection.host.isEmpty {
                        LabeledContent("Machine", value: connection.host)
                    }
                    if let cwd = s.cwd {
                        LabeledContent("Folder", value: (cwd as NSString).abbreviatingWithTildeInPath)
                        if MacHelpers.localFolderExists(cwd) {
                            HStack(spacing: 8) {
                                Button("Finder") { MacHelpers.openInFinder(cwd) }
                                    .buttonStyle(.bordered)
                                    .controlSize(.small)
                                Button("Terminal") { MacHelpers.openInTerminal(cwd) }
                                    .buttonStyle(.bordered)
                                    .controlSize(.small)
                            }
                        }
                    }
                }
            }

            if !timeline.runningTasks.isEmpty {
                Section("Running Tasks (\(timeline.runningTasks.count))") {
                    ForEach(timeline.runningTasks) { task in
                        HStack(spacing: 8) {
                            ProgressView().controlSize(.mini)
                            VStack(alignment: .leading, spacing: 2) {
                                Text(MacHelpers.displayTitle(task.tool, cwd: summary?.cwd))
                                    .font(.callout)
                                    .lineLimit(2)
                                Text(task.tool.name)
                                    .font(.caption2)
                                    .foregroundStyle(.secondary)
                            }
                        }
                    }
                }
            }

            let helpers = connection.sessions.filter { $0.helperOf == sessionId }
            if !helpers.isEmpty {
                Section("Helpers (\(helpers.count))") {
                    ForEach(helpers) { helper in
                        Button {
                            appState.selection = .session(helper.id)
                        } label: {
                            HStack(spacing: 8) {
                                AgentSquareAvatar(agent: helper.agent, size: 20, radius: 5)
                                VStack(alignment: .leading, spacing: 1) {
                                    Text(helper.name ?? helper.repoName)
                                        .font(.callout.weight(.medium))
                                    Text(Theme.label(for: helper.status))
                                        .font(.caption)
                                        .foregroundStyle(.secondary)
                                }
                                Spacer()
                            }
                        }
                        .buttonStyle(.plain)
                    }
                }
            }

            if let brief = connection.briefs[briefLead], !brief.text.isEmpty {
                Section("Goal Brief (rev \(brief.rev))") {
                    Text(brief.text)
                        .font(.callout)
                        .foregroundStyle(.secondary)
                        .textSelection(.enabled)
                    if let budget = brief.goalBudget {
                        GoalBudgetEditor(session: briefLead, budget: budget)
                    }
                    if let permit = brief.permit {
                        GoalPermitCard(session: briefLead, permit: permit,
                                       leadEnded: connection.session(briefLead)?.status == .done)
                    }
                }
            }
        }
        .listStyle(.inset)
    }
}
