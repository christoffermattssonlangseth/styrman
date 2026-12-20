import SwiftUI

/// The pinned Lead row and its per-repo lines. Plain values in, closures out: it reads
/// no environment, so the list body stays as cheap as before. Shared by every list.
struct LeadRowView: View {
    let row: LeadRow
    let selectedRepo: String?
    let open: () -> Void
    let pick: (String?) -> Void
    let rename: () -> Void
    @State private var reposExpanded = false

    private var statusText: String {
        switch row.session.status {
        case .working: "working"
        case .needsApproval: "needs you"
        case .waiting: "waiting for you"
        case .error: "error"
        default: "idle"
        }
    }

    private var statusColor: Color {
        switch row.session.status {
        case .working: Theme.live
        case .needsApproval, .waiting: .orange
        case .error: Theme.error
        default: .secondary
        }
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            Button(action: open) {
                HStack(spacing: 8) {
                    Image(systemName: "helm")
                        .foregroundStyle(.secondary)
                    Text(row.title).font(.headline)
                    Spacer(minLength: 8)
                    Circle().fill(statusColor).frame(width: 8, height: 8)
                    Text(statusText).font(.subheadline).foregroundStyle(.secondary)
                }
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .accessibilityIdentifier("lead-row")
            .contextMenu {
                Button(action: rename) { Label("Rename…", systemImage: "pencil") }
            }
            ForEach(reposExpanded ? row.repos[...] : row.collapsedRepos) { line in
                Button { pick(selectedRepo == line.repo ? nil : line.repo) } label: {
                    HStack {
                        Text(line.title)
                            .fontWeight(selectedRepo == line.repo ? .semibold : .regular)
                        Spacer(minLength: 8)
                        Text(line.detail)
                            .foregroundStyle(line.needYou > 0 ? Color.orange : .secondary)
                    }
                    .font(.subheadline)
                    .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .accessibilityIdentifier("lead-repo-\(line.repo)")
            }
            if row.hiddenRepoCount > 0 {
                let count = row.hiddenRepoCount
                Button {
                    reposExpanded.toggle()
                } label: {
                    HStack {
                        Text(reposExpanded ? "Show fewer repos" : "\(count) more \(count == 1 ? "repo" : "repos")")
                        Spacer(minLength: 8)
                        Image(systemName: reposExpanded ? "chevron.up" : "chevron.down")
                    }
                    .font(.subheadline)
                    .foregroundStyle(.secondary)
                    .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .accessibilityIdentifier("lead-repos-toggle")
            }
            if let selectedRepo, let shown = row.repos.first(where: { $0.repo == selectedRepo }) {
                Button("Showing \(shown.title) · show all") { pick(nil) }
                    .font(.caption)
                    .buttonStyle(.plain)
                    .foregroundStyle(.secondary)
            }
        }
        .padding(12)
        .background(.quaternary.opacity(0.5), in: RoundedRectangle(cornerRadius: 12))
    }
}

struct StartLeadMenu<Label: View>: View {
    let connection: DaemonConnection
    let showStartLead: Bool
    let newSession: () -> Void
    let label: () -> Label
    @State private var namingLead = false
    @State private var name = ""

    var body: some View {
        Menu {
            Button("New Session", systemImage: "plus", action: newSession)
            if showStartLead {
                Button("Start Lead") {
                    name = ""
                    namingLead = true
                }
                .disabled(connection.isDemo || connection.state != .connected)
            }
        } label: {
            label()
        } primaryAction: {
            newSession()
        }
        .alert("Start Lead", isPresented: $namingLead) {
            TextField("Name (optional)", text: $name)
            Button("Start") {
                let trimmed = name.trimmingCharacters(in: .whitespacesAndNewlines)
                connection.startLead(name: trimmed.isEmpty ? nil : trimmed)
            }
            Button("Cancel", role: .cancel) {}
        }
        .alert("Styrman", isPresented: Binding(
            get: { !namingLead && connection.startLeadError != nil },
            set: { if !$0 { connection.startLeadError = nil } }
        ), presenting: connection.startLeadError) { _ in
            Button("OK", role: .cancel) {}
        } message: { message in
            Text(message)
        }
    }
}
