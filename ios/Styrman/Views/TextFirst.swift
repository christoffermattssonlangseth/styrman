// "Text first" conversation layout: your messages and everything the agent writes to
// you stay prominent; each run of tool calls folds into one quiet steps line.

import SwiftUI

struct RecallCopyActions: View {
    let text: String
    let dismiss: () -> Void

    var body: some View {
        HStack(spacing: 14) {
            Button("Copy") { ReplyClipboard.copy(text) }
            Button("Dismiss", action: dismiss)
        }
        .buttonStyle(.borderless)
        .font(.footnote)
    }
}

/// Retained prompts whose conversation is no longer in the session list.
struct RefusedRecallRow: View {
    let recall: DaemonConnection.RefusedRecall
    let dismiss: () -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            Text(recall.text).textSelection(.enabled)
            Text(recall.reason).font(.caption2).foregroundStyle(.secondary)
            RecallCopyActions(text: recall.text, dismiss: dismiss)
        }
        .padding(8)
        .background(Theme.bubble, in: RoundedRectangle(cornerRadius: Theme.Radius.card))
    }
}

struct PromptReadReceipt: View {
    let at: Date

    var body: some View {
        Text("Read \(at.formatted(date: .omitted, time: .shortened))")
            .font(.caption2)
            .foregroundStyle(.secondary)
            .lineLimit(1)
    }
}

/// A row in the text-first conversation: either a visible timeline item, or one
/// collapsed work block holding all tools and in-between assistant remarks of a turn.
enum TextRow: Identifiable {
    case item(TimelineItem)
    case work(id: String, [TimelineItem])

    var id: String {
        switch self {
        case .item(let i): i.id
        case .work(let id, _): id
        }
    }

    /// Group timeline items into turns (a turn starts at each `.user` item).
    /// Within a turn, each run of consecutive `.tool` items folds into one `.work`
    /// row where it happened; everything else, including what the agent wrote
    /// between steps, stays visible in order. `working` no longer changes this.
    static func rows(_ items: [TimelineItem], working: Bool) -> [TextRow] {
        guard !items.isEmpty else { return [] }

        // Split into turn slices; each `.user` starts a new turn.
        var turns: [ArraySlice<TimelineItem>] = []
        var start = items.startIndex
        for i in items.indices {
            if case .user = items[i], i > start {
                turns.append(items[start..<i])
                start = i
            }
        }
        turns.append(items[start..<items.endIndex])

        // Tool calls fold into a quiet steps line per run; what the agent wrote
        // to you between them (and its answer) stays visible in order.
        var out: [TextRow] = []
        for turn in turns {
            var run: [TimelineItem] = []
            func flush() {
                if let first = run.first { out.append(.work(id: first.id, run)) }
                run.removeAll()
            }
            for item in turn {
                if case .tool = item {
                    run.append(item)
                } else {
                    flush()
                    out.append(.item(item))
                }
            }
            flush()
        }
        return out
    }
    /// The agent's latest remark in the last turn (after your last message), if any.
    static func lastRemark(_ items: [TimelineItem]) -> String? {
        for item in items.reversed() {
            switch item {
            case .user: return nil
            case .assistant(_, let text, _):
                let t = text.trimmingCharacters(in: .whitespacesAndNewlines)
                if !t.isEmpty { return t }
            default: continue
            }
        }
        return nil
    }

    /// Elapsed time of the turn containing the `.work` row at `index`:
    /// from the preceding `.user` message of that turn (or the first timestamped
    /// item in the work group) to the `.assistant` answer that follows before the
    /// next turn (or the last timestamped item in the work group).
    static func turnDuration(at index: Int, in rows: [TextRow]) -> TimeInterval? {
        guard rows.indices.contains(index), case .work(_, let items) = rows[index] else {
            return nil
        }

        // The turn's time goes on its first steps line only.
        var turnUser: Date?
        for j in stride(from: index - 1, through: 0, by: -1) {
            if case .work = rows[j] { return nil }
            if case .item(.user(_, _, _, let at, _)) = rows[j] {
                turnUser = at > .distantPast ? at : nil
                break
            }
        }
        let start: Date? = turnUser ?? items.lazy.compactMap(Self.timestamp).first
            ?? rows[..<index].lazy.reversed().compactMap { row -> Date? in
                if case .item(let item) = row { return Self.timestamp(of: item) }
                return nil
            }.first

        let end: Date? = {
            var answerEnd: Date?
            if index + 1 < rows.endIndex {
                for j in (index + 1)..<rows.endIndex {
                    if case .item(.user) = rows[j] { break }
                    if case .item(.assistant(_, _, let at)) = rows[j], at > .distantPast {
                        answerEnd = at
                    }
                }
            }
            return answerEnd ?? items.reversed().lazy.compactMap(Self.timestamp).first
        }()

        guard let start, let end else { return nil }
        return end.timeIntervalSince(start)
    }

    static func turnDuration(for workId: String, in rows: [TextRow]) -> TimeInterval? {
        guard let index = rows.firstIndex(where: {
            if case .work(let id, _) = $0 { return id == workId }
            return false
        }) else { return nil }
        return turnDuration(at: index, in: rows)
    }

    /// The turn's user message seq, for the turn's first steps line only.
    static func turnSeq(at index: Int, in rows: [TextRow]) -> UInt64? {
        guard rows.indices.contains(index), index > 0, case .work = rows[index] else { return nil }
        for j in stride(from: index - 1, through: 0, by: -1) {
            if case .work = rows[j] { return nil }
            if case .item(.user(let uid, _, _, _, _)) = rows[j] {
                let digits = uid.hasPrefix("e") ? String(uid.dropFirst()) : uid
                return UInt64(digits)
            }
        }
        return nil
    }

    static func timestamp(of item: TimelineItem) -> Date? {
        switch item {
        case .assistant(_, _, let at), .user(_, _, _, let at, _), .divider(_, _, let at),
             .notice(_, _, _, let at):
            return at > .distantPast ? at : nil
        case .tool, .permission, .plan, .file, .checks, .reasoning, .goalReport:
            return nil
        }
    }
}

struct LeadPlaybookRow<Content: View>: View {
    let presentation: LeadPlaybookPresentation
    let content: (TimelineItem) -> Content
    @State private var expanded = false

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            Button { expanded.toggle() } label: {
                HStack(spacing: 6) {
                    Image(systemName: "chevron.right")
                        .font(.caption2.weight(.medium))
                        .rotationEffect(.degrees(expanded ? 90 : 0))
                        .frame(width: 16)
                    Text(expanded ? "Lead playbook" : "Lead playbook · tap to read")
                        .lineLimit(1)
                }
                .frame(maxWidth: .infinity, alignment: .leading)
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .font(.footnote)
            .foregroundStyle(.secondary)
            .accessibilityValue(expanded ? "Expanded" : "Collapsed")

            if expanded { content(presentation.playbook) }
            if let continuation = presentation.continuation { content(continuation) }
        }
    }
}

/// One expandable line for the reasoning recorded during a turn.
struct ReasoningRow: View, Equatable {
    let notes: [String]
    @State private var expanded = false

    nonisolated static func == (a: Self, b: Self) -> Bool { a.notes == b.notes }

    var body: some View {
        let theme = Theme.selected
        let title = theme.reasoningLabel(noteCount: notes.count)
        VStack(alignment: .leading, spacing: 6) {
            Button {
                if Experiments.reasoningSpring {
                    withAnimation(Theme.Motion.settle) { expanded.toggle() }
                } else {
                    expanded.toggle()
                }
            } label: {
                HStack(spacing: 6) {
                    Image(systemName: "chevron.right")
                        .font(.caption2.weight(.medium))
                        .rotationEffect(.degrees(expanded ? 90 : 0))
                        .frame(width: 16)
                    Text(title).lineLimit(1).layoutPriority(1)
                    if !expanded, let first = notes.first {
                        Text(String(first.prefix(while: { !$0.isNewline })))
                            .lineLimit(1)
                            .opacity(theme.isCode ? 1 : 0.75)
                    }
                }
                .frame(maxWidth: .infinity, alignment: .leading)
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .accessibilityLabel(title)
            .accessibilityValue(expanded ? "Expanded" : "Collapsed")

            if expanded {
                Text(notes.joined(separator: "\n\n"))
                    .textSelection(.enabled)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    // A look with tokens: a thin rule beside the notes. Classic: nothing.
                    .padding(.leading, Theme.tokens == nil ? 0 : Theme.Spacing.md)
                    .overlay(alignment: .leading) {
                        if Theme.tokens != nil { Capsule().fill(Theme.reasoning.opacity(0.4)).frame(width: 2) }
                    }
            }
        }
        .font(theme.isCode ? Theme.font(.meta, classic: .footnote).italic() : Theme.font(.meta, classic: .footnote))
        .foregroundStyle(Theme.reasoning)
        // Reserve the collapsed line's height before a turn's first note arrives.
        .opacity(notes.isEmpty ? 0 : 1)
        .accessibilityHidden(notes.isEmpty)
        .disabled(notes.isEmpty)
    }
}

#if !os(macOS)
/// One quiet line representing everything the agent did during a turn (tools and
/// in-between remarks). Tap opens a sheet showing the folded items in order.
struct WorkLine: View, Equatable {
    let items: [TimelineItem]
    let cwd: String?
    var sessionId: String? = nil
    var agent: AgentKind? = nil
    var duration: TimeInterval? = nil
    var turnSeq: UInt64? = nil
    var running = false
    @State private var open = false
    // Handed on to the sheet explicitly: on the Mac a sheet from a row of the
    // conversation could come up without them, and tapping "Running" crashed.
    @Environment(DaemonConnection.self) private var connection: DaemonConnection?
    @Environment(Machines.self) private var machines: Machines?

    nonisolated static func == (a: Self, b: Self) -> Bool {
        a.items == b.items && a.cwd == b.cwd && a.sessionId == b.sessionId && a.agent == b.agent
            && a.duration == b.duration && a.turnSeq == b.turnSeq && a.running == b.running
    }

    private var tools: [ToolItem] {
        items.compactMap {
            if case .tool(_, let t) = $0 { return t }
            return nil
        }
    }

    var body: some View {
        let tools = self.tools
        let activeTool = tools.last
        let isRunning = running || (activeTool.map { $0.status == .pending || $0.status == .running } ?? false)
        let failed = tools.contains { $0.status == .failed }

        Button { open = true } label: {
            VStack(spacing: 0) {
                Divider().overlay(Theme.hairline)
                HStack(spacing: 6) {
                    icon(tools: tools, running: isRunning)
                        .font(.caption.weight(.medium))
                        .foregroundStyle(Theme.textSecondary)
                        .frame(width: 16)
                    if isRunning {
                        Shimmer(text: activeTool.map { StepsRow.doing($0.tool.kind) } ?? "Working", color: .secondary)
                    } else {
                        Text(Self.label(items, cwd: cwd, duration: duration))
                            .lineLimit(1)
                            .truncationMode(.tail)
                        if items.count == 1, let only = tools.first,
                           only.tool.kind == .edit, let diffs = FileDiff.from(only.tool) {
                            DiffCounts(diffs: diffs)
                        }
                        if failed {
                            Image(systemName: "exclamationmark.triangle")
                                .font(.caption2.weight(.medium))
                                .foregroundStyle(Theme.error)
                        }
                    }
                    Spacer(minLength: 4)
                    Image(systemName: "chevron.right")
                        .font(.caption2.weight(.medium))
                        .foregroundStyle(.tertiary)
                }
                .font(.footnote)
                .foregroundStyle(Theme.textSecondary)
                .padding(.vertical, 7)
                .frame(maxWidth: .infinity, alignment: .leading)
                Divider().overlay(Theme.hairline)
            }
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityHint("Shows the steps and notes from this turn")
        .waitingSheet(isPresented: $open) {
            let canReviewChanges = sessionId != nil && agent != nil && Self.hasFileEdits(items)
            if items.count == 1, let only = tools.first, !canReviewChanges {
                ToolDetailView(item: only, title: displayTitle(only.tool, cwd: cwd))
            } else {
                WorkSheet(
                    items: items,
                    cwd: cwd,
                    sessionId: sessionId,
                    agent: agent,
                    duration: duration,
                    turnSeq: turnSeq
                )
            }
        }
        .environment(connection)
        .environment(machines)
    }

    @ViewBuilder
    private func icon(tools: [ToolItem], running: Bool) -> some View {
        if let last = tools.last, running || tools.count == 1 {
            StepIcon(kind: last.tool.kind)
        } else if tools.isEmpty {
            Image(systemName: "text.bubble")
                .font(.footnote)
                .foregroundStyle(.secondary)
        } else {
            Image(systemName: "list.bullet")
                .font(.footnote)
                .foregroundStyle(.secondary)
        }
    }

    /// Summary text for a collapsed work block, e.g.
    /// "Read 6 files · edited 2 files · ran 3 commands · 2m 10s".
    static func label(_ items: [TimelineItem], cwd: String?, duration explicitDuration: TimeInterval? = nil) -> String {
        let tools: [ToolItem] = items.compactMap {
            if case .tool(_, let t) = $0 { return t }
            return nil
        }
        let base: String
        if items.count == 1, let only = tools.first {
            base = StepsRow.title(only, cwd: cwd)
        } else if !tools.isEmpty {
            base = StepsRow.summary(tools).replacingOccurrences(of: ", ", with: " · ")
        } else {
            let n = items.count
            base = n == 1 ? "1 note" : "\(n) notes"
        }
        let formatted = explicitDuration.flatMap(formatDuration) ?? duration(items)
        if let dur = formatted {
            return "\(base) · \(dur)"
        }
        return base
    }

    /// Format a turn duration ("45s", "2m 10s", "1h 5m"). Returns nil when under 5 seconds.
    static func formatDuration(_ seconds: TimeInterval) -> String? {
        guard seconds.isFinite, seconds >= 5 else { return nil }
        let total = Int(seconds.rounded())
        guard total >= 5 else { return nil }
        if total < 60 { return "\(total)s" }
        if total < 3600 {
            let m = total / 60
            let s = total % 60
            return s == 0 ? "\(m)m" : "\(m)m \(s)s"
        }
        let h = total / 3600
        let m = (total % 3600) / 60
        return m == 0 ? "\(h)h" : "\(h)h \(m)m"
    }

    /// Elapsed time from the first to the last timestamped item, when at least 5 s.
    static func duration(_ items: [TimelineItem]) -> String? {
        let times = items.compactMap(TextRow.timestamp)
        guard let first = times.first, let last = times.last else { return nil }
        return formatDuration(last.timeIntervalSince(first))
    }

    /// True if any step in the turn edited or wrote files (Claude Edit/MultiEdit/Write,
    /// Codex apply_patch, agy's edit/write/replace tools, or anything producing a FileDiff).
    static func hasFileEdits(_ items: [TimelineItem]) -> Bool {
        items.contains { item in
            guard case .tool(_, let toolItem) = item else { return false }
            return isFileEdit(toolItem.tool)
        }
    }

    static func isFileEdit(_ tool: ToolInfo) -> Bool {
        if tool.kind == .edit { return true }
        if FileDiff.from(tool) != nil { return true }
        switch tool.name {
        case "Edit", "MultiEdit", "Write", "NotebookEdit",
             "apply_patch", "ApplyPatch",
             "edit_file", "write_file", "write_to_file",
             "replace_file_content", "multi_replace_file_content":
            return true
        default:
            return false
        }
    }
}

/// The folded work of one turn: in-between remarks as calm secondary text and tool
/// calls as expandable step entries, in the exact order they happened.
private struct WorkSheet: View {
    @Environment(DaemonConnection.self) private var connection: DaemonConnection?
    let items: [TimelineItem]
    let cwd: String?
    let sessionId: String?
    let agent: AgentKind?
    let duration: TimeInterval?
    let turnSeq: UInt64?
    @Environment(\.dismiss) private var dismiss
    @State private var showChanges = false
    @State private var revertTarget: CheckpointInfo?

    private var canReviewChanges: Bool {
        sessionId != nil && agent != nil && WorkLine.hasFileEdits(items)
    }

    private var turnCheckpoint: CheckpointInfo? {
        guard let connection, connection.checkpointsSupported, let sessionId, let turnSeq else { return nil }
        return connection.checkpoints[sessionId]?.first { $0.seq == turnSeq }
    }

    var body: some View {
        NavigationStack {
            ScrollView {
                VStack(alignment: .leading, spacing: 0) {
                    if canReviewChanges, let agent {
                        HStack(spacing: 10) {
                            Button {
                                showChanges = true
                            } label: {
                                HStack(spacing: 8) {
                                    Image(systemName: "doc.text.magnifyingglass")
                                        .foregroundStyle(Theme.color(for: agent))
                                    Text("Review changes")
                                        .font(.subheadline.weight(.semibold))
                                        .foregroundStyle(Theme.textPrimary)
                                    Spacer(minLength: 4)
                                    Image(systemName: "chevron.right")
                                        .font(.caption.weight(.semibold))
                                        .foregroundStyle(.tertiary)
                                }
                                .padding(.horizontal, 14)
                                .padding(.vertical, 12)
                                .frame(maxWidth: .infinity, alignment: .leading)
                                .background(Theme.surface, in: RoundedRectangle(cornerRadius: 12, style: .continuous))
                                .overlay(
                                    RoundedRectangle(cornerRadius: 12, style: .continuous)
                                        .strokeBorder(Theme.hairline, lineWidth: 1)
                                )
                            }
                            .buttonStyle(.plain)

                            if let cp = turnCheckpoint, cp.tooBig == nil {
                                Button {
                                    revertTarget = cp
                                } label: {
                                    Label("Revert this turn", systemImage: "arrow.uturn.backward")
                                        .font(.subheadline.weight(.semibold))
                                        .foregroundStyle(.red)
                                        .padding(.horizontal, 12)
                                        .padding(.vertical, 12)
                                        .background(Theme.surface, in: RoundedRectangle(cornerRadius: 12, style: .continuous))
                                        .overlay(
                                            RoundedRectangle(cornerRadius: 12, style: .continuous)
                                                .strokeBorder(Theme.hairline, lineWidth: 1)
                                        )
                                }
                                .buttonStyle(.plain)
                            }
                        }
                        .padding(.bottom, turnCheckpoint?.tooBig == nil ? 16 : 6)

                        if let reason = turnCheckpoint?.tooBig {
                            Text("Undo unavailable for this turn: \(reason)")
                                .font(.caption)
                                .foregroundStyle(Theme.textSecondary)
                                .padding(.bottom, 14)
                        }
                    }

                    ForEach(Array(items.enumerated()), id: \.element.id) { index, item in
                        let isLast = index == items.count - 1
                        switch item {
                        case .tool(_, let tool):
                            StepEntry(item: tool, cwd: cwd, last: isLast)
                        case .assistant(_, let text, _):
                            WorkRemarkEntry(text: text, last: isLast)
                        default:
                            EmptyView()
                        }
                    }
                }
                .padding(16)
            }
            .background(Theme.canvas)
            .navigationTitle(WorkLine.label(items, cwd: cwd, duration: duration))
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .topBarLeading) {
                    Button { dismiss() } label: { Image(systemName: "xmark") }
                        .accessibilityLabel("Close")
                }
            }
            .waitingSheet(isPresented: $showChanges) {
                if let sessionId, let agent {
                    ChangesSheet(sessionId: sessionId, agent: agent, cwd: cwd)
                }
            }
            .waitingSheet(item: $revertTarget) { cp in
                if let sessionId, let agent {
                    RevertPreviewSheet(sessionId: sessionId, agent: agent, seq: cp.seq, title: cp.label)
                }
            }
            .environment(connection)
            .onAppear {
                if let sessionId, let connection, connection.checkpointsSupported {
                    connection.getCheckpoints(sessionId)
                }
            }
        }
        .presentationDetents([.medium, .large])
        .presentationDragIndicator(.visible)
    }
}

/// An in-between assistant remark inside `WorkSheet`, aligned with `StepEntry`'s rail.
private struct WorkRemarkEntry: View {
    let text: String
    let last: Bool

    var body: some View {
        HStack(alignment: .top, spacing: 12) {
            VStack(spacing: 6) {
                Image(systemName: "text.bubble")
                    .font(.footnote)
                    .foregroundStyle(.secondary)
                    .frame(height: 22)
                if !last {
                    Rectangle()
                        .fill(Color.secondary.opacity(0.3))
                        .frame(width: 1)
                        .frame(maxHeight: .infinity)
                }
            }
            .frame(width: 22)
            ReplyText(raw: text, selectable: true)
                .opacity(0.75)
                .frame(maxWidth: .infinity, alignment: .leading)
                .padding(.bottom, last ? 0 : 22)
        }
    }
}
#endif

/// Shown when part of a conversation never reached this device.
struct HistoryIncompleteHint: View {
    let timeline: SessionTimeline

    var body: some View {
        if timeline.historyIncomplete {
            Label("History incomplete", systemImage: "exclamationmark.triangle")
                .font(.footnote)
                .foregroundStyle(.secondary)
                .frame(maxWidth: .infinity)
                .accessibilityHint("Some updates from your Mac couldn’t be loaded.")
        }
    }
}
