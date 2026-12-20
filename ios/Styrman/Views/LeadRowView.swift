import SwiftUI

/// The pinned Lead row and its per-repo lines. Plain values in, closures out: it reads
/// no environment, so the list body stays as cheap as before. Shared by every list.
struct LeadRowView: View {
    let row: LeadRow
    let selectedRepo: String?
    let open: () -> Void
    let pick: (String?) -> Void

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
                    Text("Lead").font(.headline)
                    Spacer(minLength: 8)
                    Circle().fill(statusColor).frame(width: 8, height: 8)
                    Text(statusText).font(.subheadline).foregroundStyle(.secondary)
                }
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .accessibilityIdentifier("lead-row")
            ForEach(row.repos) { line in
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
