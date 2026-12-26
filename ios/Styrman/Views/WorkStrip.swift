import SwiftUI
#if os(iOS)
import UIKit
#endif

/// The features a session is working on, above its conversation: one line ("3 in
/// progress · 1 ready to install"), tap for a row per item, tap a row for its
/// details (stage, note, helper sessions, commit). Shown only when the session
/// has items: helpers it started, or `styr work add`; or while a Lead waits for
/// results (`styr lead wait`). Observes this session's
/// items only (`SessionWork`), never the session list.
struct WorkStrip: View {
    @Environment(\.textSizing) private var textSizing
    let session: String
    let work: SessionWork
    let connection: DaemonConnection
    /// Opens a session (a helper), the way the host navigates.
    let open: (String) -> Void

    /// Sessions whose strip is open, space-separated: collapsed by default,
    /// remembered per session for this window. Not a setting.
    @SceneStorage("workStrip.open") private var openSessions = ""
    @State private var selected: WorkItem?
    @State private var pendingOpen: String?
    /// The keyboard is up (a message is being typed): the strip folds so it never
    /// squeezes the message box. Not remembered: it opens again when the keyboard goes.
    @State private var keyboardUp = false

    private var expanded: Bool { WorkSummary.isOpen(session, in: openSessions) && !keyboardUp }

    var body: some View {
        // The keyboard listeners sit on this always-present wrapper, not inside the
        // `if`: they are mounted with the conversation, before any item arrives, so
        // a keyboard that is already up is known when the first items show.
        Group { content }
        #if os(iOS)
            .onReceive(NotificationCenter.default.publisher(for: UIResponder.keyboardWillShowNotification)) { _ in
                if !keyboardUp { withAnimation(.snappy(duration: 0.2)) { keyboardUp = true } }
            }
            .onReceive(NotificationCenter.default.publisher(for: UIResponder.keyboardWillHideNotification)) { _ in
                if keyboardUp { withAnimation(.snappy(duration: 0.2)) { keyboardUp = false } }
            }
        #endif
    }

    @ViewBuilder private var content: some View {
        let items = WorkSummary.visible(work.items)
        if !items.isEmpty || work.wait != nil {
            let line = WorkSummary.header(items, wait: work.wait)
            VStack(spacing: 0) {
                Divider().overlay(Theme.hairline)
                Button {
                    withAnimation(.snappy(duration: 0.2)) {
                        openSessions = WorkSummary.toggle(session, in: openSessions)
                    }
                } label: {
                    HStack(spacing: 6) {
                        Image(systemName: "checklist").font(.caption.weight(.medium)).foregroundStyle(Theme.textSecondary)
                        Text("Work").font(.caption.weight(.semibold)).foregroundStyle(Theme.textPrimary)
                        Text(line)
                            .font(.caption)
                            .foregroundStyle(Theme.textSecondary)
                            .lineLimit(1).truncationMode(.tail)
                        Spacer(minLength: 4)
                        Image(systemName: "chevron.down")
                            .font(.caption2.weight(.medium))
                            .foregroundStyle(.tertiary)
                            .rotationEffect(.degrees(expanded ? 180 : 0))
                    }
                    .padding(.horizontal, Theme.Spacing.md).padding(.vertical, 6)
                    .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .accessibilityIdentifier("work-strip")
                .accessibilityLabel("Work: \(line)")
                .accessibilityHint(WorkSummary.headerHint(open: WorkSummary.isOpen(session, in: openSessions), keyboardUp: keyboardUp))
                if expanded {
                    // As tall as its rows, at most about four; the rest scrolls
                    // inside. (`frame(maxHeight:)` would fill the cap with space.)
                    HeightCap(max: WorkSummary.openMaxHeight) { ScrollView {
                        VStack(spacing: 0) {
                            if let wait = work.wait { LeadWaitRows(wait: wait) }
                            let rows = WorkSummary.expandedRows(items)
                            // The latest line only when there's room: few rows.
                            ForEach(rows) { item in
                                Button { selected = item } label: {
                                    WorkStripRow(item: item, helperAgents: helperAgents(item),
                                                 showsDetail: rows.count <= WorkSummary.detailMaxRows)
                                }
                                .buttonStyle(.plain)
                                .accessibilityIdentifier("work-item")
                                .accessibilityLabel("\(item.title), \(WorkSummary.stageText(item))")
                                .accessibilityHint("Shows its details")
                            }
                            if items.count > WorkSummary.expandedMax {
                                Text("\(items.count - WorkSummary.expandedMax) more in the Work list")
                                    .font(.caption2)
                                    .foregroundStyle(Theme.textSecondary)
                                    .frame(maxWidth: .infinity, alignment: .leading)
                                    .padding(.horizontal, Theme.Spacing.md).padding(.vertical, 4)
                            }
                        }
                        .padding(.bottom, 4)
                    } }
                    .transition(.opacity)
                }
            }
            .frame(maxWidth: Theme.readingWidth)
            .frame(maxWidth: .infinity)
            .background(Theme.canvas)
            .sheet(item: $selected, onDismiss: {
                if let target = pendingOpen {
                    pendingOpen = nil
                    open(target)
                }
            }) { item in
                WorkItemSheet(item: work.items.first { $0.id == item.id } ?? item, connection: connection) { helper in
                    pendingOpen = helper
                    selected = nil
                }
                .carryingTextSize(textSizing)
            }
        }
    }
}

extension WorkStrip {
    /// The agents of an item's helpers, for their coloured dots (up to four).
    fileprivate func helperAgents(_ item: WorkItem) -> [AgentKind] {
        item.helpers.prefix(4).compactMap { connection.session($0)?.agent }
    }
}

/// What a Lead waits for: a row per result, with the ones already in.
struct LeadWaitRows: View {
    let wait: LeadWait

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            ForEach(Array(wait.items.enumerated()), id: \.offset) { _, item in
                HStack(spacing: 6) {
                    Text(item.label).font(.caption).foregroundStyle(Theme.textPrimary)
                        .lineLimit(1).truncationMode(.middle)
                    Spacer(minLength: 4)
                    Text(WorkSummary.waitOutcome(item.outcome)).font(.caption2)
                        .foregroundStyle(item.outcome == .failed ? Theme.attention : Theme.textSecondary)
                }
                .accessibilityElement(children: .combine)
            }
            Text("Wakes the Lead by \(WorkProgress.time(wait.deadline)) at the latest")
                .font(.caption2).foregroundStyle(Theme.textSecondary)
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .padding(.horizontal, Theme.Spacing.md).padding(.vertical, 4)
        .accessibilityIdentifier("lead-wait")
    }
}

/// Its one view's height at this width, up to `max`, whatever height is offered.
struct HeightCap: Layout {
    let max: CGFloat

    func sizeThatFits(proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) -> CGSize {
        let ideal = subviews.first?.sizeThatFits(.init(width: proposal.width, height: nil)) ?? .zero
        return CGSize(width: ideal.width, height: min(ideal.height, max))
    }

    func placeSubviews(in bounds: CGRect, proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) {
        subviews.first?.place(at: bounds.origin, proposal: .init(bounds.size))
    }
}

/// What the strip shows, apart from the views (tested in WorkStripTests).
enum WorkSummary {
    /// Rows the open strip shows at most.
    static let expandedMax = 6
    /// The open strip's height cap: about four rows; the rest scrolls inside.
    static let openMaxHeight: CGFloat = 4 * 36
    /// Latest lines show only while the open strip has this many rows or fewer.
    static let detailMaxRows = 3

    /// What tapping the header does. While the keyboard is up the strip stays folded
    /// whatever the tap, which only changes whether it opens once the keyboard goes.
    static func headerHint(open: Bool, keyboardUp: Bool) -> String {
        switch (open, keyboardUp) {
        case (true, false): return "Hides the work items"
        case (false, false): return "Shows the work items"
        case (true, true): return "Keeps the work items folded after the keyboard hides"
        case (false, true): return "Opens the work items after the keyboard hides"
        }
    }

    /// The open strip's rows: needing you first, then the newest.
    static func expandedRows(_ items: [WorkItem]) -> [WorkItem] {
        guard items.count > expandedMax else { return items }
        let needs = items.filter { $0.shownStage == .needsYou }
        let rest = items.filter { $0.shownStage != .needsYou }.sorted { $0.updatedMs > $1.updatedMs }
        return Array((needs + rest).prefix(expandedMax))
    }

    /// Dropped items go at once; installed ones after the local midnight that
    /// follows (the strip is for today's work).
    static func visible(_ items: [WorkItem], now: Date = .now, calendar: Calendar = .current) -> [WorkItem] {
        let today = calendar.startOfDay(for: now)
        return items.filter { item in
            switch item.stage {
            case .dropped: false
            case .installed: item.updated >= today
            default: true
            }
        }
    }

    /// "1 needs you · 3 in progress · 1 ready to install".
    static func line(_ items: [WorkItem]) -> String {
        var needs = 0, progress = 0, ready = 0, installed = 0
        for item in items {
            switch item.shownStage {
            case .needsYou: needs += 1
            case .ready: ready += 1
            case .installed: installed += 1
            case .dropped: break
            case .writing, .review, .fixing, .checks, .unknown: progress += 1
            }
        }
        var parts: [String] = []
        if needs > 0 { parts.append("\(needs) needs you") }
        if progress > 0 { parts.append("\(progress) in progress") }
        if ready > 0 { parts.append("\(ready) ready to install") }
        if installed > 0 { parts.append("\(installed) installed") }
        return parts.joined(separator: " · ")
    }

    /// The items' line, then "waiting for 2 of 3 results" while a Lead waits.
    static func header(_ items: [WorkItem], wait: LeadWait?) -> String {
        guard let wait else { return line(items) }
        let waiting = wait.open == 0
            ? "results are in"
            : "waiting for \(wait.open) of \(wait.items.count) results"
        return items.isEmpty ? waiting : "\(line(items)) · \(waiting)"
    }

    static func waitOutcome(_ outcome: LeadWait.Outcome) -> String {
        switch outcome {
        case .pending: "Waiting"
        case .done: "Done"
        case .failed: "Failed"
        case .cancelled: "Cancelled"
        case .unknown: ""
        }
    }

    /// The stage as the row says it: "Helper finished" while styrd leaves a
    /// finished helper's item for the agent to mark.
    static func stageText(_ item: WorkItem) -> String {
        let stage = item.shownStage
        if item.helpersFinished && (stage == .writing || stage == .fixing) {
            return "Helper finished"
        }
        return stage.label
    }

    /// A helper's name for the sheet: its name, else its folder or worktree name
    /// ("rev-autohandoff"), else its agent. Never the prompt (its title is that).
    /// A role word follows when the session has one ("review").
    static func helperTitle(_ session: SessionSummary?, id: String) -> String {
        guard let session else { return "Session \(id.suffix(8))" }
        var base = session.agent.displayName
        if let name = session.name, !name.isEmpty {
            base = name
        } else if let cwd = session.cwd, !cwd.isEmpty, !URL(fileURLWithPath: cwd).lastPathComponent.isEmpty {
            base = URL(fileURLWithPath: cwd).lastPathComponent
        }
        if let role = session.role, !role.isEmpty, role != "lead" {
            return "\(base) · \(role)"
        }
        return base
    }

    /// "Codex · done": the agent and the session's status.
    static func helperDetail(_ session: SessionSummary) -> String {
        let status: String
        switch session.status {
        case .working: status = "working"
        case .needsApproval: status = "needs approval"
        case .waiting: status = "waiting"
        case .error: status = "error"
        case .done: status = "done"
        case .unknown: status = ""
        }
        return status.isEmpty ? session.agent.displayName : "\(session.agent.displayName) · \(status)"
    }

    static func isOpen(_ session: String, in list: String) -> Bool {
        list.split(separator: " ").contains { $0 == session }
    }

    /// Opens or closes `session`'s strip; keeps the last 30 open ones.
    static func toggle(_ session: String, in list: String) -> String {
        var ids = list.split(separator: " ").map(String.init)
        if let index = ids.firstIndex(of: session) {
            ids.remove(at: index)
        } else {
            ids.append(session)
        }
        return ids.suffix(30).joined(separator: " ")
    }

    /// Green only for an explicit Ready: a finished helper or a passing run isn't.
    static func color(_ item: WorkItem) -> Color {
        switch item.shownStage {
        case .needsYou: Theme.attention
        case .ready: Theme.live
        case .installed, .dropped: Theme.textSecondary
        case .writing, .review, .fixing, .checks, .unknown:
            item.helpersFinished ? Theme.textSecondary : Theme.accent
        }
    }
}

struct WorkStageChip: View {
    let item: WorkItem

    var body: some View {
        let color = WorkSummary.color(item)
        Text(WorkSummary.stageText(item))
            .font(.caption2.weight(.semibold))
            .foregroundStyle(color)
            .padding(.horizontal, 6).padding(.vertical, 2)
            .background(color.opacity(0.12), in: Capsule())
            .lineLimit(1)
            .fixedSize()
    }
}

/// Where an item is on Writing → Review → Fixing → Checks → Ready → Installed.
enum WorkProgress {
    static let path: [WorkItem.Stage] = [.writing, .review, .fixing, .checks, .ready, .installed]

    /// Its stage if that's on the path, else (needs you, dropped) the last step it
    /// was on; Writing when there's no history.
    static func current(_ item: WorkItem) -> WorkItem.Stage {
        if path.contains(item.stage) { return item.stage }
        return item.steps.last { path.contains($0.stage) }?.stage ?? .writing
    }

    static func index(_ item: WorkItem) -> Int { path.firstIndex(of: current(item)) ?? 0 }

    /// When it last entered `stage`, if it did.
    static func reached(_ stage: WorkItem.Stage, in item: WorkItem) -> Date? {
        item.steps.last { $0.stage == stage }?.at
    }

    /// "Review · step 2 of 6".
    static func hint(_ item: WorkItem) -> String {
        "\(current(item).label) · step \(index(item) + 1) of \(path.count)"
    }

    /// The row's second line: the note, else what a helper last said, else the
    /// stage. Never `latest`, which can be a raw command.
    static func secondLine(_ item: WorkItem) -> String {
        if let note = item.note, !note.isEmpty { return note }
        if let status = item.status, !status.isEmpty { return status }
        return WorkSummary.stageText(item)
    }

    /// "2 of 3 verified · device tap test missing"; nil without conditions (as
    /// `verified_line` in styr-core).
    static func verifiedLine(_ item: WorkItem) -> String? {
        let all = item.conditions
        guard !all.isEmpty else { return nil }
        let verified = all.filter { $0.state == .verified }.count
        var line = "\(verified) of \(all.count) verified"
        if let open = all.first(where: { $0.state != .verified }) {
            line += " · \(open.text) \(word(open.state))"
        }
        return line
    }

    static func word(_ state: WorkItem.Condition.State) -> String {
        switch state {
        case .verified: "verified"
        case .reported: "only reported"
        case .stale: "out of date"
        case .failed: "failed"
        case .missing: "missing"
        }
    }

    /// A row's second line: the time left (when history says), then what's left
    /// to verify, else `secondLine`.
    static func rowLine(_ item: WorkItem, now: Date = .now) -> String {
        [item.time?.label(now: now), verifiedLine(item) ?? secondLine(item)]
            .compactMap { $0 }.joined(separator: " · ")
    }

    /// "14:05" today, "Dec 19" before.
    static func time(_ date: Date, calendar: Calendar = .current) -> String {
        calendar.isDateInToday(date)
            ? date.formatted(.dateTime.hour().minute())
            : date.formatted(.dateTime.month(.abbreviated).day())
    }
}

/// Six dots, filled up to the current step: the row's progress hint.
struct WorkDots: View {
    let item: WorkItem

    var body: some View {
        let current = WorkProgress.index(item)
        let tint = WorkSummary.color(item)
        HStack(spacing: 2) {
            ForEach(0..<WorkProgress.path.count, id: \.self) { i in
                Circle()
                    .fill(i <= current ? tint : Theme.hairline)
                    .frame(width: i == current ? 6 : 4, height: i == current ? 6 : 4)
            }
        }
        .accessibilityElement()
        .accessibilityLabel(WorkProgress.hint(item))
    }
}

/// One feature: title, its progress dots and stage, and the newest status line.
struct WorkItemRow: View {
    let item: WorkItem
    /// Shown before the title in the cross-session list ("harbor").
    var context: String? = nil

    var body: some View {
        HStack(alignment: .firstTextBaseline, spacing: 8) {
            VStack(alignment: .leading, spacing: 1) {
                Text(item.title)
                    .font(.caption.weight(.medium))
                    .foregroundStyle(Theme.textPrimary)
                    .lineLimit(1).truncationMode(.tail)
                WorkRowLine(item: item, context: context)
            }
            Spacer(minLength: 4)
            WorkDots(item: item)
            WorkStageChip(item: item)
        }
        .padding(.horizontal, Theme.Spacing.md).padding(.vertical, 4)
        .contentShape(Rectangle())
    }
}

/// One strip row, dense: helper dots in their agents' colours, the title, the
/// progress dots, a "Needs you" badge when it is needed, and the latest line
/// under it when there's room. The stage name is in the dots, so no chip.
/// (The Work list keeps `WorkItemRow`.)
struct WorkStripRow: View {
    let item: WorkItem
    /// The agents of the item's helpers, one coloured dot each.
    let helperAgents: [AgentKind]
    var showsDetail = true

    var body: some View {
        HStack(alignment: .firstTextBaseline, spacing: 6) {
            VStack(alignment: .leading, spacing: 1) {
                HStack(spacing: 5) {
                    ForEach(Array(helperAgents.enumerated()), id: \.offset) { _, agent in
                        Circle().fill(Theme.color(for: agent)).frame(width: 6, height: 6)
                    }
                    Text(item.title)
                        .font(.caption.weight(.medium))
                        .foregroundStyle(Theme.textPrimary)
                        .lineLimit(1).truncationMode(.tail)
                }
                if showsDetail {
                    WorkRowLine(item: item)
                }
            }
            Spacer(minLength: 4)
            if item.shownStage == .needsYou {
                WorkStageChip(item: item)
            }
            WorkDots(item: item)
        }
        .padding(.horizontal, Theme.Spacing.md).padding(.vertical, 4)
        .contentShape(Rectangle())
    }
}

/// A row's second line. It ticks by the minute only while it shows a time.
private struct WorkRowLine: View {
    let item: WorkItem
    var context: String? = nil

    var body: some View {
        if item.time == nil {
            line(.now)
        } else {
            TimelineView(.everyMinute) { line($0.date) }
        }
    }

    private func line(_ now: Date) -> some View {
        Text([context, WorkProgress.rowLine(item, now: now)].compactMap({ $0 }).nonEmptyJoined ?? "")
            .font(.caption2)
            .foregroundStyle(Theme.textSecondary)
            .lineLimit(1).truncationMode(.tail)
    }
}

private extension Array where Element == String {
    var nonEmptyJoined: String? {
        let parts = filter { !$0.isEmpty }
        return parts.isEmpty ? nil : parts.joined(separator: " · ")
    }
}

/// Writing → Review → … as a vertical list, one row per step: a check for the
/// steps passed (with when each began), the current step highlighted, the
/// steps still to come dimmed. Always fits the width.
private struct WorkStepLine: View {
    let item: WorkItem

    var body: some View {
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
}

/// The note records progress. A newer helper status or checks run belongs in Latest.
struct WorkOutline {
    let bullets: [String]
    let done: String?

    init?(_ item: WorkItem) {
        let bullets = item.outline.map { $0.trimmingCharacters(in: .whitespacesAndNewlines) }
            .filter { !$0.isEmpty }
        let note = item.note?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
        guard !bullets.isEmpty else { return nil }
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
            .accessibilityElement(children: .combine)
            .accessibilityIdentifier("work-outline")
        }
    }
}

/// Each condition with the evidence behind it; an agent's claim is shown apart.
/// The owner's own conditions can be confirmed here.
private struct WorkConditionsSection: View {
    let item: WorkItem
    let connection: DaemonConnection

    var body: some View {
        Section(WorkProgress.verifiedLine(item)?.components(separatedBy: " · ").first ?? "Conditions") {
            ForEach(item.conditions.indices, id: \.self) { i in
                row(item.conditions[i])
            }
        }
    }

    private func row(_ condition: WorkItem.Condition) -> some View {
        let verified = condition.state == .verified
        return HStack(alignment: .firstTextBaseline, spacing: 8) {
            Image(systemName: verified ? "checkmark.circle.fill"
                  : condition.state == .failed ? "xmark.octagon" : "circle")
                .foregroundStyle(verified ? Theme.live
                                 : condition.state == .failed ? Theme.error : Theme.textSecondary)
                .accessibilityHidden(true)
            VStack(alignment: .leading, spacing: 2) {
                Text(condition.text).foregroundStyle(Theme.textPrimary)
                Text(detail(condition))
                    .font(.caption)
                    .foregroundStyle(Theme.textSecondary)
                if let claim = condition.claim {
                    Text("Agent says: \(claim)")
                        .font(.caption)
                        .foregroundStyle(Theme.textSecondary)
                }
            }
            Spacer(minLength: 4)
            if condition.kind == "owner" && connection.canConfirmWork {
                Button(verified ? "Undo" : "Confirm") {
                    connection.confirmWork(item, condition: condition.text, undo: verified)
                }
                .buttonStyle(.borderless)
                .accessibilityIdentifier("work-confirm")
            }
        }
    }

    private func detail(_ condition: WorkItem.Condition) -> String {
        [WorkProgress.word(condition.state).capitalized, condition.evidence,
         condition.at.map { WorkProgress.time($0) }]
            .compactMap { $0 }.joined(separator: " · ")
    }
}

/// One item, progress first: its steps and the newest status, then helpers
/// (tap to open), checks and commit.
struct WorkItemSheet: View {
    let item: WorkItem
    let connection: DaemonConnection
    let openHelper: (String) -> Void
    @Environment(\.dismiss) private var dismiss

    var body: some View {
        let outline = WorkOutline(item)
        NavigationStack {
            List {
                Section {
                    VStack(alignment: .leading, spacing: 8) {
                        Text(item.title).font(.headline).foregroundStyle(Theme.textPrimary)
                        WorkStepLine(item: item)
                        // A badge only when it says something the step line doesn't
                        // (Needs you, Dropped, Helper finished), never the current step again.
                        if showsBadge {
                            WorkStageChip(item: item)
                        }
                        if WorkProgress.secondLine(item) != outline?.done {
                            Text(WorkProgress.secondLine(item))
                                .font(.subheadline)
                                .foregroundStyle(Theme.textPrimary)
                                .accessibilityIdentifier("work-latest")
                        }
                        if let time = item.time {
                            TimelineView(.everyMinute) { context in
                                Text(time.label(now: context.date))
                                    .font(.subheadline)
                                    .foregroundStyle(Theme.textSecondary)
                                    .accessibilityIdentifier("work-time-left")
                            }
                        }
                        if let idle = item.idle {
                            Text(idle)
                                .font(.footnote)
                                .foregroundStyle(Theme.textSecondary)
                                .accessibilityIdentifier("work-idle")
                        } else {
                            Text("Updated \(updated.formatted(.relative(presentation: .named)))")
                                .font(.footnote)
                                .foregroundStyle(Theme.textSecondary)
                        }
                    }
                    .padding(.vertical, 2)
                }
                if !item.conditions.isEmpty {
                    WorkConditionsSection(item: item, connection: connection)
                }
                if let outline {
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

    /// The newest change: the item's own, or its helpers' and checks'.
    private var updated: Date { max(item.updated, item.latest?.at ?? item.updated) }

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
