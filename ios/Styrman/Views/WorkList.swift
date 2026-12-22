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
                WorkListDetail(item: item, connection: conn) { helper in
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

/// The note records progress. A newer helper status or checks run belongs in Latest.
struct WorkOutline {
    let bullets: [String]
    let done: String?

    init?(_ item: WorkItem) {
        let bullets = item.outline.map { $0.trimmingCharacters(in: .whitespacesAndNewlines) }
            .filter { !$0.isEmpty }
        let note = item.note?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
        guard !bullets.isEmpty || !note.isEmpty else { return nil }
        self.bullets = bullets
        done = note.isEmpty ? nil : note
    }
}

private struct WorkOutlineSection: View {
    let outline: WorkOutline

    var body: some View {
        Section("Outline") {
            VStack(alignment: .leading, spacing: 5) {
                ForEach(outline.bullets.indices, id: \.self) { i in
                    HStack(alignment: .firstTextBaseline, spacing: 6) {
                        Text("•").foregroundStyle(Theme.textSecondary).accessibilityHidden(true)
                        Text(outline.bullets[i]).foregroundStyle(Theme.textPrimary)
                    }
                }
                if let done = outline.done {
                    Text("Done so far: \(done)")
                        .foregroundStyle(Theme.textSecondary)
                }
            }
            .font(.subheadline)
            .padding(.vertical, 2)
            .accessibilityIdentifier("work-outline")
        }
    }
}

/// Work-tab detail. Match the conversation sheet’s progress card and actions,
/// with the feature outline immediately after the card.
private struct WorkListDetail: View {
    let item: WorkItem
    let connection: DaemonConnection
    let openHelper: (String) -> Void
    @Environment(\.dismiss) private var dismiss

    var body: some View {
        NavigationStack {
            List {
                Section {
                    VStack(alignment: .leading, spacing: 8) {
                        Text(item.title).font(.headline).foregroundStyle(Theme.textPrimary)
                        stepLine
                        // A badge only when it says something the step line doesn't
                        // (Needs you, Dropped, Helper finished), never the current step again.
                        if showsBadge {
                            WorkStageChip(item: item)
                        }
                        if let latest = item.latest, !latest.text.isEmpty {
                            Text("Latest: \(latest.text) · \(latest.at.formatted(.relative(presentation: .named)))")
                                .font(.subheadline)
                                .foregroundStyle(Theme.textPrimary)
                                .accessibilityIdentifier("work-latest")
                        } else {
                            Text("Updated \(item.updated.formatted(.relative(presentation: .named)))")
                                .font(.subheadline)
                                .foregroundStyle(Theme.textSecondary)
                        }
                    }
                    .padding(.vertical, 2)
                }
                if let outline = WorkOutline(item) {
                    WorkOutlineSection(outline: outline)
                }
                if !item.helpers.isEmpty {
                    Section("Helpers") {
                        ForEach(item.helpers, id: \.self) { id in
                            Button { openHelper(id) } label: { helperRow(id) }
                                .accessibilityIdentifier("work-helper")
                        }
                    }
                }
                if let checks = item.checks {
                    Section("Checks") {
                        Label(checks.headline, systemImage: checks.isRunning ? "hourglass"
                              : checks.isPassed ? "checkmark.seal" : "xmark.octagon")
                            .foregroundStyle(checks.isBad ? Theme.error : Theme.textPrimary)
                        Text(Date(timeIntervalSince1970: Double(checks.startedMs) / 1000)
                                .formatted(.relative(presentation: .named)))
                            .font(.footnote)
                            .foregroundStyle(Theme.textSecondary)
                    }
                }
                if let commit = item.commit, !commit.isEmpty {
                    Section("Commit") {
                        Text(commit)
                            .font(.callout.monospaced())
                            .textSelection(.enabled)
                    }
                }
            }
            .navigationTitle("Work")
            .toolbar {
                ToolbarItem(placement: .confirmationAction) {
                    Button("Done") { dismiss() }
                }
            }
        }
        #if os(macOS)
        .frame(minWidth: 420, minHeight: 360)
        #endif
    }

    @ViewBuilder private var stepLine: some View {
        let current = WorkProgress.index(item)
        let dropped = item.stage == .dropped
        let tint = WorkSummary.color(item)
        VStack(alignment: .leading, spacing: 2) {
            ForEach(Array(WorkProgress.path.enumerated()), id: \.offset) { i, stage in
                let isCurrent = i == current && !dropped
                let isPassed = i < current
                let reached = i <= current ? WorkProgress.reached(stage, in: item) : nil
                HStack(spacing: 8) {
                    Image(systemName: isCurrent ? "circle.inset.filled" : isPassed ? "checkmark.circle.fill" : "circle")
                        .font(.caption)
                        .foregroundStyle(isCurrent ? tint : isPassed ? Theme.textSecondary : Theme.hairline)
                        .frame(width: 16)
                    Text(stage.label)
                        .font(.subheadline.weight(isCurrent ? .semibold : .regular))
                        .foregroundStyle(isCurrent ? tint : isPassed ? Theme.textPrimary : Theme.textSecondary)
                    Spacer(minLength: 8)
                    if let reached {
                        Text(WorkProgress.time(reached))
                            .font(.caption.monospacedDigit())
                            .foregroundStyle(Theme.textSecondary)
                    }
                }
                .padding(.horizontal, 8).padding(.vertical, 4)
                .frame(maxWidth: .infinity, alignment: .leading)
                .background(isCurrent ? tint.opacity(0.12) : .clear, in: RoundedRectangle(cornerRadius: 6))
                .opacity(!isCurrent && !isPassed ? 0.55 : 1)
            }
        }
        .accessibilityElement(children: .combine)
        .accessibilityLabel(dropped ? "Dropped" : WorkProgress.hint(item))
    }

    /// Needs you (Needs you, Dropped, Helper finished) differs from the current step.
    private var showsBadge: Bool {
        if item.shownStage == .needsYou || item.stage == .dropped { return true }
        return item.helpersFinished && WorkSummary.stageText(item) != WorkProgress.current(item).label
    }

    @ViewBuilder private func helperRow(_ id: String) -> some View {
        let summary = connection.session(id)
        HStack(spacing: 8) {
            Image(systemName: "arrow.turn.down.right").font(.caption).foregroundStyle(Theme.textSecondary)
            VStack(alignment: .leading, spacing: 1) {
                Text(WorkSummary.helperTitle(summary, id: id))
                    .foregroundStyle(Theme.textPrimary)
                    .lineLimit(1)
                if let summary {
                    Text(WorkSummary.helperDetail(summary))
                        .font(.caption)
                        .foregroundStyle(Theme.textSecondary)
                        .lineLimit(1)
                }
            }
            Spacer(minLength: 4)
            if item.asking == id {
                Image(systemName: "hand.raised.fill").font(.caption).foregroundStyle(Theme.attention)
                    .accessibilityLabel("Needs you")
            }
            Image(systemName: "chevron.right").font(.caption2.weight(.medium)).foregroundStyle(.tertiary)
        }
        .contentShape(Rectangle())
    }
}
