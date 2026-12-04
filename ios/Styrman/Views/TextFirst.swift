// "Text first" conversation layout: your message and the agent's final answer stay
// prominent; every tool call and in-between remark in a turn folds into one quiet line.

import SwiftUI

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
    /// Within each turn, the last `.assistant` item stays visible as the answer
    /// unless `working` is true on the last turn (in which case all its assistant
    /// items are still in-progress work). All `.tool` items and earlier `.assistant`
    /// items of a turn fold into one `.work` row placed right after the user message
    /// (or at the first folded item for any leading items before the first `.user`).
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

        var out: [TextRow] = []
        for (turnIndex, turn) in turns.enumerated() {
            let isLastTurn = turnIndex == turns.count - 1
            let answerIndex: Int? = (isLastTurn && working) ? nil : turn.lastIndex {
                if case .assistant = $0 { return true }
                return false
            }

            var folded: [TimelineItem] = []
            var firstFoldedIndex: Int?
            for i in turn.indices {
                switch turn[i] {
                case .tool:
                    if firstFoldedIndex == nil { firstFoldedIndex = i }
                    folded.append(turn[i])
                case .assistant where i != answerIndex:
                    if firstFoldedIndex == nil { firstFoldedIndex = i }
                    folded.append(turn[i])
                default:
                    break
                }
            }

            guard let firstFolded = folded.first, let insertAt = firstFoldedIndex else {
                for item in turn { out.append(.item(item)) }
                continue
            }

            let startsWithUser: Bool = if case .user = turn[turn.startIndex] { true } else { false }
            var emittedWork = false

            for i in turn.indices {
                let item = turn[i]
                if startsWithUser && i == turn.startIndex {
                    out.append(.item(item))
                    out.append(.work(id: firstFolded.id, folded))
                    emittedWork = true
                    continue
                }
                if !emittedWork && i == insertAt {
                    out.append(.work(id: firstFolded.id, folded))
                    emittedWork = true
                }
                switch item {
                case .tool:
                    continue
                case .assistant where i != answerIndex:
                    continue
                default:
                    out.append(.item(item))
                }
            }
        }
        return out
    }
}

/// One quiet line representing everything the agent did during a turn (tools and
/// in-between remarks). Tap opens a sheet showing the folded items in order.
struct WorkLine: View {
    let items: [TimelineItem]
    let cwd: String?
    var running = false
    @State private var open = false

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
            HStack(spacing: 8) {
                icon(tools: tools, running: isRunning)
                    .frame(width: 18)
                if isRunning {
                    Shimmer(text: activeTool.map { StepsRow.doing($0.tool.kind) } ?? "Working", color: .secondary)
                } else {
                    Text(Self.label(items, cwd: cwd))
                        .lineLimit(1)
                        .truncationMode(.tail)
                    if items.count == 1, let only = tools.first,
                       only.tool.kind == .edit, let diffs = FileDiff.from(only.tool) {
                        DiffCounts(diffs: diffs)
                    }
                    if failed {
                        Image(systemName: "exclamationmark.triangle")
                            .font(.caption)
                            .foregroundStyle(.orange)
                    }
                }
                Image(systemName: "chevron.right")
                    .font(.system(size: 9, weight: .semibold))
                    .foregroundStyle(.tertiary)
                Spacer(minLength: 0)
            }
            .font(.footnote)
            .foregroundStyle(Theme.textSecondary)
            .frame(maxWidth: .infinity, alignment: .leading)
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityHint("Shows the steps and notes from this turn")
        .sheet(isPresented: $open) {
            if items.count == 1, let only = tools.first {
                ToolDetailView(item: only, title: displayTitle(only.tool, cwd: cwd))
            } else {
                WorkSheet(items: items, cwd: cwd)
            }
        }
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
    /// "Read 6 files · edited 2 files · ran 3 commands · 3 min".
    static func label(_ items: [TimelineItem], cwd: String?) -> String {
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
        if let dur = duration(items) {
            return "\(base) · \(dur)"
        }
        return base
    }

    /// Elapsed time from the first to the last timestamped item, when at least 1 s.
    static func duration(_ items: [TimelineItem]) -> String? {
        let times: [Date] = items.compactMap { item in
            switch item {
            case .assistant(_, _, let at), .user(_, _, _, let at), .divider(_, _, let at):
                return at > .distantPast ? at : nil
            case .notice(_, _, _, let at):
                return at > .distantPast ? at : nil
            case .tool, .permission, .plan, .file:
                return nil
            }
        }
        guard let first = times.first, let last = times.last else { return nil }
        let secs = Int(last.timeIntervalSince(first).rounded())
        guard secs >= 1 else { return nil }
        if secs < 60 { return "\(secs)s" }
        let mins = Int((Double(secs) / 60).rounded())
        if mins < 60 { return "\(mins) min" }
        let h = secs / 3600
        let m = (secs % 3600) / 60
        return m == 0 ? "\(h)h" : "\(h)h \(m)m"
    }
}

/// The folded work of one turn: in-between remarks as calm secondary text and tool
/// calls as expandable step entries, in the exact order they happened.
private struct WorkSheet: View {
    let items: [TimelineItem]
    let cwd: String?
    @Environment(\.dismiss) private var dismiss

    var body: some View {
        NavigationStack {
            ScrollView {
                VStack(alignment: .leading, spacing: 0) {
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
            .navigationTitle(WorkLine.label(items, cwd: cwd))
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .topBarLeading) {
                    Button { dismiss() } label: { Image(systemName: "xmark") }
                        .accessibilityLabel("Close")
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
