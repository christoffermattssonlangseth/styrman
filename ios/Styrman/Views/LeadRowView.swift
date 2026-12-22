import SwiftUI

/// The pinned Lead row and its per-repo lines. Plain values in, closures out: it reads
/// no environment, so the list body stays as cheap as before. Shared by every list.
struct LeadRowView: View {
    let row: LeadRow
    let selectedRepo: String?
    let open: () -> Void
    let pick: (String?) -> Void
    let rename: () -> Void
    /// Nil when this device can't give the Lead a goal: the item is then left out.
    let goal: (() -> Void)?
    @State private var disclosure = LeadRepoDisclosure.initial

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
            HStack(spacing: 8) {
                Button(action: open) {
                    HStack(spacing: 8) {
                        Image(systemName: "helm")
                            .foregroundStyle(.secondary)
                        VStack(alignment: .leading, spacing: 2) {
                            HStack(spacing: 8) {
                                Text(row.title).font(.headline)
                                Spacer(minLength: 8)
                                Circle().fill(statusColor).frame(width: 8, height: 8)
                                Text(statusText).font(.subheadline).foregroundStyle(.secondary)
                            }
                            Text(row.summary)
                                .font(.subheadline)
                                .foregroundStyle(.secondary)
                                .lineLimit(1)
                        }
                    }
                    .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .accessibilityIdentifier("lead-row")
                .contextMenu {
                    Button(action: rename) { Label("Rename…", systemImage: "pencil") }
                    if let goal {
                        Button(action: goal) { Label("Give a goal…", systemImage: "target") }
                    }
                }
                if !row.repos.isEmpty {
                    Button {
                        disclosure = disclosure.isExpanded ? .folded : .preview
                    } label: {
                        Image(systemName: disclosure.isExpanded ? "chevron.down" : "chevron.right")
                            .font(.caption.weight(.semibold))
                            .foregroundStyle(.secondary)
                            .frame(minWidth: 32, minHeight: 44)
                            .contentShape(Rectangle())
                    }
                    .buttonStyle(.plain)
                    .accessibilityLabel(disclosure.isExpanded ? "Hide repos" : "Show repos")
                    .accessibilityIdentifier("lead-repos-disclosure")
                }
            }
            ForEach(disclosure.visibleRepos(in: row)) { line in
                // Keep the filter button sized to the name. The sibling button fills
                // the remaining width, including the gap before the repo status.
                HStack(spacing: 0) {
                    Button { pick(selectedRepo == line.repo ? nil : line.repo) } label: {
                        Text(line.title)
                            .underline()
                            .fontWeight(selectedRepo == line.repo ? .semibold : .regular)
                            .contentShape(Rectangle())
                    }
                    .buttonStyle(.plain)
                    .accessibilityIdentifier("lead-repo-\(line.repo)")

                    Button(action: open) {
                        HStack {
                            Spacer(minLength: 8)
                            Text(line.detail)
                                .foregroundStyle(line.needYou > 0 ? Color.orange : .secondary)
                        }
                        .contentShape(Rectangle())
                    }
                    .buttonStyle(.plain)
                    .accessibilityLabel("Open \(row.title), \(line.title): \(line.detail)")
                    .accessibilityIdentifier("lead-repo-open-\(line.repo)")
                }
                .font(.subheadline)
            }
            if disclosure.isExpanded, row.hiddenRepoCount > 0 {
                let count = row.hiddenRepoCount
                Button {
                    disclosure = disclosure == .all ? .preview : .all
                } label: {
                    HStack {
                        Text(disclosure == .all ? "Show fewer repos" : "\(count) more \(count == 1 ? "repo" : "repos")")
                        Spacer(minLength: 8)
                        Image(systemName: disclosure == .all ? "chevron.up" : "chevron.down")
                    }
                    .font(.subheadline)
                    .foregroundStyle(.secondary)
                    .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .accessibilityIdentifier("lead-repos-toggle")
            }
            if let clearTitle = row.clearFilterTitle(for: selectedRepo) {
                Button(clearTitle) { pick(nil) }
                    .font(.caption)
                    .buttonStyle(.plain)
                    .foregroundStyle(.secondary)
                    .accessibilityIdentifier("lead-repo-clear")
            }
        }
        .padding(12)
        .background {
            // A plain button behind the content covers the gaps and lets the list
            // and the foreground header handle swipes and context menus.
            Button(action: open) {
                RoundedRectangle(cornerRadius: 12)
                    .fill(.quaternary.opacity(0.5))
                    .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .accessibilityHidden(true)
        }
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
