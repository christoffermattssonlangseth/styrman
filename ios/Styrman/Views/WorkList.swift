import SwiftUI

/// The session list's Work row: one folded line of counts, needs you first.
/// Plain values in, a closure out (like `LeadRowView`); the caller hides it when
/// nothing needs you or is under way (`WorkIndex.shown`).
struct WorkRowView: View {
    let index: WorkIndex
    let open: () -> Void

    var body: some View {
        Button(action: open) {
            HStack(spacing: 8) {
                Image(systemName: "checklist")
                    .foregroundStyle(.secondary)
                Text("Work").font(.headline)
                Spacer(minLength: 8)
                if index.counts.needsYou > 0 {
                    Circle().fill(.orange).frame(width: 8, height: 8)
                }
                Text(index.line)
                    .font(.subheadline)
                    .foregroundStyle(.secondary)
                    .lineLimit(1).truncationMode(.tail)
                Image(systemName: "chevron.right")
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(.tertiary)
            }
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityIdentifier("work-row")
        .accessibilityLabel("Work: \(index.line)")
        .accessibilityHint("Shows the work list")
    }
}

/// What a Work list row leads to, for the host to open once the list is closed.
enum WorkListTarget: Equatable {
    case session(machine: String, id: String)
    case jobs
    case nights

    /// A session opens on the Mac that sent the row (`Machines.request`); the
    /// rest, and a machine that's gone meanwhile, go to `other`.
    @MainActor
    static func open(_ target: WorkListTarget, in machines: Machines, else other: (WorkListTarget) -> Void) {
        if case .session(let machine, let id) = target, let connection = machines.machine(machine) {
            machines.request(id, on: connection)
        } else {
            other(target)
        }
    }
}

/// The Work list across sessions and machines: needs you, then active, then
/// ready and recent. Feature rows open their detail (progress first); job and
/// night rows open Jobs and Night runs. Takes the precomputed `WorkIndex` and
/// looks a machine up only on a tap.
struct WorkListView: View {
    @Environment(\.textSizing) private var textSizing
    let index: WorkIndex
    let connection: (String) -> DaemonConnection?
    /// Close the list and open this.
    let go: (WorkListTarget) -> Void
    @Environment(\.dismiss) private var dismiss
    @State private var selected: WorkIndex.Row?
    /// A helper tapped in an item's detail: opened once that sheet is gone.
    @State private var pending: WorkListTarget?

    private static let groups: [(WorkEntry.Group, String)] = [
        (.needsYou, "Needs you"), (.active, "Active"), (.recent, "Ready and recent"),
    ]

    var body: some View {
        NavigationStack {
            List {
                ForEach(Self.groups, id: \.0) { group, title in
                    let rows = index.rows.filter { $0.entry.group == group }
                    if !rows.isEmpty {
                        Section(title) {
                            ForEach(rows) { row in
                                Button { tap(row) } label: { WorkListRow(row: row) }
                                    .buttonStyle(.plain)
                                    .accessibilityIdentifier("work-list-row")
                            }
                        }
                    }
                }
                if index.more > 0 {
                    Text("\(index.more) more not shown")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
                if index.rows.isEmpty {
                    Text("Nothing under way.")
                        .foregroundStyle(.secondary)
                }
            }
            .navigationTitle("Work")
            #if os(iOS)
            .navigationBarTitleDisplayMode(.inline)
            #endif
            .toolbar {
                ToolbarItem(placement: .confirmationAction) { Button("Done") { dismiss() } }
            }
        }
        .sheet(item: $selected, onDismiss: {
            if let target = pending {
                pending = nil
                go(target)
            }
        }) { row in
            if let item = Self.item(of: index.rows.first { $0.id == row.id } ?? row),
               let conn = connection(row.machine) {
                WorkItemSheet(item: item, connection: conn) { helper in
                    pending = .session(machine: row.machine, id: helper)
                    selected = nil
                }
                .carryingTextSize(textSizing)
            }
        }
    }

    private static func item(of row: WorkIndex.Row) -> WorkItem? {
        if case .feature(let item) = row.entry.kind { item } else { nil }
    }

    private func tap(_ row: WorkIndex.Row) {
        switch row.entry.kind {
        case .feature: selected = row
        case .job: go(.jobs)
        case .night: go(.nights)
        }
    }
}

/// One row of the Work list: a feature (as in the strip, with its progress), a
/// job run or a night run.
struct WorkListRow: View {
    let row: WorkIndex.Row

    private var context: String? {
        let parts = [row.entry.repo, row.host].compactMap { $0 }.filter { !$0.isEmpty }
        return parts.isEmpty ? nil : parts.joined(separator: " · ")
    }

    var body: some View {
        switch row.entry.kind {
        case .feature(let item):
            WorkItemRow(item: item, context: context)
                .accessibilityLabel("\(item.title), \(WorkProgress.hint(item))")
        case .job(let job):
            line(symbol: "clock.arrow.circlepath", title: job.job,
                 detail: [context, job.waiting ?? job.summary].compactMap { $0 }.joined(separator: " · "),
                 chip: WorkListText.jobOutcome(job.outcome), attention: row.entry.group == .needsYou)
        case .night(let night):
            line(symbol: "moon.stars", title: night.title.isEmpty ? "Night run" : night.title,
                 detail: [context, night.error].compactMap { $0 }.joined(separator: " · "),
                 chip: WorkListText.nightState(night.state), attention: night.state == "failed")
        }
    }

    private func line(symbol: String, title: String, detail: String, chip: String, attention: Bool) -> some View {
        HStack(alignment: .firstTextBaseline, spacing: 8) {
            Image(systemName: symbol).font(.caption).foregroundStyle(Theme.textSecondary)
            VStack(alignment: .leading, spacing: 1) {
                Text(title)
                    .font(.caption.weight(.medium))
                    .foregroundStyle(Theme.textPrimary)
                    .lineLimit(1).truncationMode(.tail)
                if !detail.isEmpty {
                    Text(detail)
                        .font(.caption2)
                        .foregroundStyle(Theme.textSecondary)
                        .lineLimit(1).truncationMode(.tail)
                }
            }
            Spacer(minLength: 4)
            let color: Color = attention ? .orange : Theme.textSecondary
            Text(chip)
                .font(.caption2.weight(.semibold))
                .foregroundStyle(color)
                .padding(.horizontal, 6).padding(.vertical, 2)
                .background(color.opacity(0.12), in: Capsule())
                .lineLimit(1)
                .fixedSize()
        }
        .padding(.horizontal, Theme.Spacing.md).padding(.vertical, 4)
        .contentShape(Rectangle())
        .accessibilityElement(children: .combine)
    }
}

/// Words for job and night states in the Work list (tested in WorkStripTests).
enum WorkListText {
    static func jobOutcome(_ outcome: String) -> String {
        switch outcome {
        case "running": "Running"
        case "queued": "Queued"
        case "ready": "Ready"
        case "failed": "Failed"
        case "no_change": "No change"
        case "skipped": "Skipped"
        default: outcome.capitalized
        }
    }

    static func nightState(_ state: String) -> String {
        switch state {
        case "reported": "Report ready"
        case "failed": "Failed"
        case "stopped": "Stopped"
        case "building": "Building"
        case "analysing": "Analysing"
        case "evaluating": "Evaluating"
        case "frozen": "Frozen"
        case "locked": "Starting"
        default: state.capitalized
        }
    }
}
