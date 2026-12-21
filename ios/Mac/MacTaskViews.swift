import AppKit
import SwiftUI

/// Tasks for people in the native Mac Inbox: the open queue, the closed ones folded
/// away (with "Show older"), and the sheets that open a task or hand it off. The
/// queue refreshes on `tasks_changed` in `DaemonConnection`, as on iOS.
struct MacTaskSection: View {
    @Environment(\.textSizing) private var textSizing
    @Environment(Machines.self) private var machines
    @State private var opened: ActiveTask?
    @State private var handoff: ActiveTask?
    @State private var showClosed = false

    var body: some View {
        let open = machines.openTasks
        let closed = machines.closedTasks
        Group {
            if !open.isEmpty {
                ForEach(open, id: \.task.id) { entry in
                    VStack(alignment: .leading, spacing: Theme.Spacing.sm) {
                        row(entry)
                            .taskRowActions(entry.task, connection: entry.connection,
                                            handOff: { handoff = ActiveTask(task: entry.task, connection: entry.connection) },
                                            visibleMenu: true)
                        TaskClaimBar(task: entry.task) {
                            handoff = ActiveTask(task: entry.task, connection: entry.connection)
                        }
                        .environment(entry.connection)
                        .padding(.horizontal, 4)
                    }
                }
            }
            if !closed.isEmpty {
                Button {
                    withAnimation(.snappy) { showClosed.toggle() }
                } label: {
                    HStack {
                        Text("Closed tasks · \(closed.count)")
                            .font(.subheadline.weight(.semibold))
                            .foregroundStyle(Theme.textSecondary)
                        Spacer()
                        Image(systemName: "chevron.right")
                            .font(.caption.weight(.semibold))
                            .foregroundStyle(.tertiary)
                            .rotationEffect(.degrees(showClosed ? 90 : 0))
                    }
                    .padding(.vertical, 6)
                    .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                if showClosed {
                    ForEach(closed, id: \.task.id) { entry in
                        row(entry).opacity(0.8)
                    }
                    if machines.canShowOlderClosedTasks {
                        TaskShowOlderRow(loading: machines.loadingOlderClosedTasks) {
                            Task { await machines.showOlderClosedTasks() }
                        }
                    }
                }
            }
        }
        .sheet(item: $opened) { active in
            MacTaskSheet(task: active.task, initialDetail: active.initialDetail)
                .environment(active.connection)
                .carryingTextSize(textSizing)
                .frame(minWidth: 520, idealWidth: 600, minHeight: 560, idealHeight: 680)
        }
        .sheet(item: $handoff) { active in
            TaskHandoffSheet(task: active.task)
                .environment(active.connection)
                .carryingTextSize(textSizing)
                .frame(minWidth: 420, idealWidth: 460, minHeight: 420, idealHeight: 520)
        }
    }

    private func row(_ entry: (task: TaskSummary, connection: DaemonConnection)) -> some View {
        TaskSummaryRow(
            task: entry.task,
            machine: machines.several ? entry.connection.host : nil,
            myPersonId: entry.connection.currentTeamPerson?.id,
            teamMode: entry.connection.teamModeSupported,
            inboxCard: true
        ) {
            opened = ActiveTask(task: entry.task, connection: entry.connection)
        }
    }
}

/// Opens one task: the shared task screen for every type but swipe, which gets a
/// card list here (the iOS card deck screen is built on UIKit).
struct MacTaskSheet: View {
    let task: TaskSummary
    var initialDetail: TaskDetail? = nil

    var body: some View {
        if task.kind == .swipe {
            MacSwipeTaskView(taskId: task.id, titleHint: task.title, initialDetail: initialDetail)
        } else {
            TaskView(taskId: task.id, titleHint: task.title, initialDetail: initialDetail)
        }
    }
}

/// What a swipe card's answer buttons say: the task's labels, or yes / no.
enum MacSwipeChoices {
    struct Choice: Equatable, Identifiable {
        let label: String
        let symbol: String
        var id: String { label }
    }

    static func choices(_ labels: DeckLabels?) -> [Choice] {
        let labels = labels ?? DeckLabels(right: "yes", left: "no", up: nil)
        var out = [Choice(label: labels.right, symbol: "checkmark"),
                   Choice(label: labels.left, symbol: "xmark")]
        if let up = labels.up, !up.isEmpty { out.append(Choice(label: up, symbol: "arrow.up")) }
        return out
    }
}

/// A swipe task as a list of cards with the same answers as the deck screen: tap a
/// label to answer, tap it again (or Clear) to undo. Answers post per card.
struct MacSwipeTaskView: View {
    @Environment(\.textSizing) private var textSizing
    @Environment(DaemonConnection.self) private var connection
    @Environment(\.dismiss) private var dismiss
    let taskId: String
    let titleHint: String?
    var initialDetail: TaskDetail? = nil

    @State private var detail: TaskDetail?
    @State private var loadError: String?
    @State private var sendError: String?
    @State private var busyItem: String?
    @State private var showHandoff = false

    var body: some View {
        VStack(spacing: 0) {
            HStack {
                Text(detail?.summary.title ?? titleHint ?? "Task")
                    .font(.headline)
                    .lineLimit(1)
                Spacer()
                Button("Done") { dismiss() }
                    .keyboardShortcut(.cancelAction)
            }
            .padding(Theme.Spacing.lg)
            Divider()
            content
        }
        .background(Theme.canvas)
        .sheet(isPresented: $showHandoff) {
            if let summary = detail?.summary {
                TaskHandoffSheet(task: summary) { claim in self.detail?.summary.claim = claim }
                    .environment(connection)
                    .carryingTextSize(textSizing)
                    .macSheet(width: 460, height: 520)
            }
        }
        .task {
            if let initialDetail { detail = initialDetail; return }
            do { detail = try await connection.fetchTask(taskId) } catch { loadError = error.localizedDescription }
        }
    }

    @ViewBuilder
    private var content: some View {
        if let loadError {
            ContentUnavailableView("Couldn't open the task", systemImage: "exclamationmark.triangle",
                                   description: Text(loadError))
        } else if let detail {
            ScrollView {
                VStack(alignment: .leading, spacing: Theme.Spacing.md) {
                    let answered = detail.items.filter { detail.answers[$0.id] != nil }.count
                    HStack {
                        Text("\(answered) of \(detail.items.count) answered")
                            .font(.subheadline.monospacedDigit())
                            .foregroundStyle(Theme.textSecondary)
                        Spacer()
                    }
                    ProgressView(value: Double(answered), total: Double(max(1, detail.items.count)))
                        .tint(Theme.accent)
                    TaskClaimBar(task: detail.summary, handOff: { showHandoff = true }) { claim in self.detail?.summary.claim = claim }
                    if !detail.summary.isOpen {
                        Label("This task is \(TaskSummaryRow.stateText(detail.summary.state).lowercased()): answers can't change.",
                              systemImage: "lock")
                            .font(.footnote)
                            .foregroundStyle(Theme.textSecondary)
                    }
                    if let sendError {
                        Label(sendError, systemImage: "exclamationmark.triangle.fill")
                            .font(.footnote)
                            .foregroundStyle(Theme.error)
                    }
                    ForEach(Array(detail.items.enumerated()), id: \.element.id) { n, item in
                        card(n, item, detail)
                    }
                }
                .padding(Theme.Spacing.lg)
            }
        } else {
            ProgressView("Loading…").frame(maxWidth: .infinity, maxHeight: .infinity)
        }
    }

    private func card(_ n: Int, _ item: TaskItem, _ detail: TaskDetail) -> some View {
        let current = detail.answers[item.id]?.string
        let choices = MacSwipeChoices.choices(detail.summary.labels)
        var lines: [String] = []
        var hasImage = false
        if case let .swipe(image, _, channel, sample) = item.content {
            lines = [channel, sample].compactMap { $0 }.filter { !$0.trimmingCharacters(in: .whitespaces).isEmpty }
            hasImage = !(image ?? "").isEmpty
        }
        if lines.isEmpty, let prompt = item.displayPrompt { lines = [prompt] }
        return VStack(alignment: .leading, spacing: Theme.Spacing.sm) {
            if hasImage { MacTaskAssetImage(taskId: taskId, item: n) }
            ForEach(lines, id: \.self) { Text($0).textSelection(.enabled) }
            HStack(spacing: Theme.Spacing.sm) {
                ForEach(choices) { choice in
                    Button {
                        Task { await answer(item, choice.label == current ? nil : choice.label) }
                    } label: {
                        Label(choice.label, systemImage: choice.symbol)
                    }
                    .buttonStyle(.borderedProminent)
                    .tint(choice.label == current ? Theme.accent : .gray)
                    .disabled(!detail.summary.isOpen || busyItem != nil)
                }
                if busyItem == item.id { ProgressView().controlSize(.small) }
            }
        }
        .padding(Theme.Spacing.md)
        .frame(maxWidth: .infinity, alignment: .leading)
        .styrmanCard(accentBar: current == nil ? Theme.accent : Theme.textSecondary)
    }

    private func answer(_ item: TaskItem, _ label: String?) async {
        busyItem = item.id
        sendError = nil
        defer { busyItem = nil }
        do {
            let value: JSONValue = label.map { TaskAnswerValue.swipe($0) } ?? .null
            let progress = try await connection.postTaskAnswer(taskId, itemId: item.id, answer: value)
            if label == nil { detail?.answers[item.id] = nil } else { detail?.answers[item.id] = value }
            detail?.summary.answered = progress.answered
            detail?.summary.total = progress.total
            detail?.summary.state = progress.state
        } catch {
            sendError = error.localizedDescription
        }
    }
}

/// A swipe card's picture, fetched into memory only.
private struct MacTaskAssetImage: View {
    @Environment(DaemonConnection.self) private var connection
    let taskId: String
    let item: Int
    @State private var image: NSImage?
    @State private var failed = false

    var body: some View {
        Group {
            if let image {
                Image(nsImage: image).resizable().scaledToFit().frame(maxHeight: 260)
            } else if failed {
                Label("Image not available", systemImage: "photo.badge.exclamationmark")
                    .font(.caption).foregroundStyle(Theme.textSecondary)
            } else {
                ProgressView().frame(maxWidth: .infinity, minHeight: 80)
            }
        }
        .task {
            guard image == nil else { return }
            if let data = try? await connection.fetchTaskAsset(taskId, item: item).data, let img = NSImage(data: data) {
                image = img
            } else {
                failed = true
            }
        }
    }
}
