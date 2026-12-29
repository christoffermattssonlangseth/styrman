// One task for people, one item at a time (see docs/card-deck.md, "Tasks for
// people"): pick, compare, form and approve, drawn from `TaskDetail`. Answers
// post per item; the progress comes from the reply. Images and files are kept
// in memory only and dropped when the screen closes. Swipe tasks open in the
// card deck screen instead (`TaskSheet`).

import PDFKit
import SwiftUI
import UniformTypeIdentifiers
#if canImport(UIKit)
import UIKit
typealias TaskPlatformImage = UIImage
#else
import AppKit
typealias TaskPlatformImage = NSImage
#endif

extension Image {
    init(taskImage: TaskPlatformImage) {
        #if canImport(UIKit)
        self.init(uiImage: taskImage)
        #else
        self.init(nsImage: taskImage)
        #endif
    }
}

extension View {
    /// An inline navigation title on iOS; the native Mac app has no such setting.
    @ViewBuilder
    func taskInlineTitle() -> some View {
        #if os(macOS)
        self
        #else
        navigationBarTitleDisplayMode(.inline)
        #endif
    }
}

extension ToolbarItemPlacement {
    /// "Done" at the trailing end of the top bar (iOS), or the confirm button of a Mac sheet.
    static var taskDone: ToolbarItemPlacement {
        #if os(macOS)
        .confirmationAction
        #else
        .topBarTrailing
        #endif
    }
}

@MainActor
@Observable
final class TaskController {
    let taskId: String
    private(set) var detail: TaskDetail?
    private(set) var isLoading = true
    private(set) var loadError: String?
    /// The item on screen.
    var index = 0
    /// Shown once every item has an answer (until "Go through again").
    var showingDone = false
    private(set) var sending = false
    var sendError: String?
    /// In-memory images by "item-slot".
    private(set) var images: [String: TaskPlatformImage] = [:]
    private(set) var failedImages: Set<String> = []
    /// An approval's file, in memory only.
    private(set) var attachment: (item: Int, data: Data, mime: String?)?
    private(set) var attachmentLoading = false

    @ObservationIgnored private weak var connection: DaemonConnection?
    @ObservationIgnored private var imageLoads: Set<String> = []

    init(taskId: String, connection: DaemonConnection?) {
        self.taskId = taskId
        self.connection = connection
    }

    /// Already loaded (tests, previews): no network.
    init(fixture: TaskDetail, images: [String: TaskPlatformImage] = [:]) {
        self.taskId = fixture.id
        self.detail = fixture
        self.images = images
        self.isLoading = false
        self.index = min(fixture.firstUnansweredIndex, max(0, fixture.items.count - 1))
        self.showingDone = !fixture.items.isEmpty && fixture.firstUnansweredIndex == fixture.items.count
    }

    var items: [TaskItem] { detail?.items ?? [] }
    var currentItem: TaskItem? { items.indices.contains(index) ? items[index] : nil }
    var answeredCount: Int { items.filter { detail?.answers[$0.id] != nil }.count }
    var isOpen: Bool { detail?.summary.isOpen ?? false }

    func answer(for item: TaskItem) -> JSONValue? { detail?.answers[item.id] }

    nonisolated static func key(_ n: Int, _ slot: Int) -> String { "\(n)-\(slot)" }

    func image(_ n: Int, slot: Int) -> TaskPlatformImage? { images[Self.key(n, slot)] }
    func imageFailed(_ n: Int, slot: Int) -> Bool { failedImages.contains(Self.key(n, slot)) }

    func load(initialDetail: TaskDetail? = nil) async {
        guard let connection else {
            loadError = "Not connected to a Mac."
            isLoading = false
            return
        }
        isLoading = true
        loadError = nil
        do {
            let d: TaskDetail
            if let initialDetail {
                d = initialDetail
            } else {
                d = try await connection.fetchTask(taskId)
            }
            detail = d
            let first = d.firstUnansweredIndex
            index = min(first, max(0, d.items.count - 1))
            showingDone = !d.items.isEmpty && first == d.items.count
        } catch {
            loadError = error.localizedDescription
        }
        isLoading = false
    }

    /// The image slots an item shows.
    nonisolated static func slots(_ item: TaskItem) -> [Int] {
        switch item.content {
        case let .pick(options, _): options.enumerated().filter { $0.element.hasImage }.map(\.offset)
        case let .compare(a, b): (a.hasImage ? [0] : []) + (b.hasImage ? [1] : [])
        default: []
        }
    }

    /// Fetches the images of an item (and the next one, ahead), once each.
    func loadImages(around n: Int) async {
        guard let connection else { return }
        let wanted = [n, n + 1].filter { items.indices.contains($0) }
            .flatMap { i in Self.slots(items[i]).map { (i, $0) } }
            .filter { images[Self.key($0.0, $0.1)] == nil && !imageLoads.contains(Self.key($0.0, $0.1)) }
        guard !wanted.isEmpty else { return }
        for (i, slot) in wanted { imageLoads.insert(Self.key(i, slot)) }
        let id = taskId
        await withTaskGroup(of: (String, TaskPlatformImage?).self) { group in
            for (i, slot) in wanted {
                group.addTask {
                    let data = try? await connection.fetchTaskAsset(id, item: i, slot: slot).data
                    return (Self.key(i, slot), data.flatMap(TaskPlatformImage.init(data:)))
                }
            }
            for await (key, image) in group {
                if let image { images[key] = image } else { failedImages.insert(key) }
            }
        }
    }

    func loadAttachment(item n: Int) async {
        guard let connection, attachment?.item != n, !attachmentLoading else { return }
        attachmentLoading = true
        defer { attachmentLoading = false }
        do {
            let (data, mime) = try await connection.fetchTaskAsset(taskId, item: n, slot: 0)
            attachment = (n, data, mime)
        } catch {
            sendError = error.localizedDescription
        }
    }

    /// Posts the current item's answer; on success records it, takes the progress
    /// from the reply and moves to the next unanswered item (or the done state).
    @discardableResult
    func submit(_ value: JSONValue) async -> Bool {
        guard let item = currentItem, let connection, !sending else { return false }
        sending = true
        sendError = nil
        defer { sending = false }
        do {
            let progress = try await connection.postTaskAnswer(taskId, itemId: item.id, answer: value)
            record(item.id, value, progress: progress)
            advance()
            return true
        } catch {
            sendError = error.localizedDescription
            return false
        }
    }

    /// Records an accepted answer and the reply's progress.
    func record(_ itemId: String, _ value: JSONValue, progress: DeckAnswerResponse) {
        if value == .null { detail?.answers[itemId] = nil } else { detail?.answers[itemId] = value }
        detail?.summary.answered = progress.answered
        detail?.summary.total = progress.total
        detail?.summary.state = progress.state
    }

    func advance() {
        guard let detail else { return }
        let unanswered = detail.items.indices.filter { detail.answers[detail.items[$0].id] == nil }
        if let next = unanswered.first(where: { $0 > index }) ?? unanswered.first {
            index = next
        } else {
            showingDone = true
        }
    }

    func goThroughAgain() {
        showingDone = false
        index = 0
    }

    func setClaim(_ claim: InboxClaim?) {
        detail?.summary.claim = claim
    }

    /// The task went back to its agent: closed, with the reason shown.
    func setReturned(_ summary: TaskSummary) {
        detail?.summary = summary
        sendError = nil
    }

    func release() {
        images.removeAll(keepingCapacity: false)
        imageLoads.removeAll()
        failedImages.removeAll()
        attachment = nil
        if let connection { Task { await connection.refreshHumanTasks() } }
    }
}

struct TaskView: View {
    @Environment(\.textSizing) private var textSizing
    @Environment(DaemonConnection.self) private var connection
    @Environment(\.dismiss) private var dismiss
    let taskId: String
    let titleHint: String?
    var fixtureController: TaskController? = nil
    var initialDetail: TaskDetail? = nil

    @State private var controller: TaskController?
    @State private var showHandoff = false
    @State private var showReturn = false

    private var ctrl: TaskController? { fixtureController ?? controller }

    var body: some View {
        NavigationStack {
            Group {
                if let ctrl {
                    content(ctrl)
                } else {
                    ProgressView().frame(maxWidth: .infinity, maxHeight: .infinity)
                }
            }
            .background(Theme.canvas.ignoresSafeArea())
            .navigationTitle(ctrl?.detail?.summary.title ?? titleHint ?? "Task")
            .taskInlineTitle()
            .toolbar {
                ToolbarItem(placement: .taskDone) {
                    Button("Done") { dismiss() }
                        .keyboardShortcut(.cancelAction)
                }
            }
        }
        .task {
            guard fixtureController == nil, controller == nil else { return }
            let c = TaskController(taskId: taskId, connection: connection)
            controller = c
            await c.load(initialDetail: initialDetail)
        }
        .onDisappear { controller?.release() }
        .sheet(isPresented: $showHandoff) {
            if let summary = ctrl?.detail?.summary {
                TaskHandoffSheet(task: summary) { ctrl?.setClaim($0) }
                    .environment(connection)
                    .carryingTextSize(textSizing)
                    .macSheet(width: 460, height: 520)
            }
        }
        .sheet(isPresented: $showReturn) {
            if let summary = ctrl?.detail?.summary {
                TaskReturnSheet(task: summary) { ctrl?.setReturned($0) }
                    .environment(connection)
                    .carryingTextSize(textSizing)
                    .macSheet(width: 460, height: 380)
            }
        }
    }

    @ViewBuilder
    private func content(_ ctrl: TaskController) -> some View {
        if ctrl.isLoading {
            ProgressView("Loading…").frame(maxWidth: .infinity, maxHeight: .infinity)
        } else if let error = ctrl.loadError {
            ContentUnavailableView("Couldn't open the task", systemImage: "exclamationmark.triangle",
                                   description: Text(error))
        } else if let detail = ctrl.detail {
            if !detail.summary.kind.isKnown {
                TaskUnsupportedView()
            } else if detail.items.isEmpty {
                ContentUnavailableView("Nothing to answer", systemImage: "tray")
            } else if ctrl.showingDone {
                doneView(ctrl, detail)
            } else {
                itemScreen(ctrl, detail)
            }
        }
    }

    private func header(_ ctrl: TaskController, _ detail: TaskDetail) -> some View {
        VStack(alignment: .leading, spacing: Theme.Spacing.sm) {
            HStack(spacing: 6) {
                Text("\(min(ctrl.index + 1, detail.items.count)) of \(detail.items.count)")
                    .font(.subheadline.weight(.semibold).monospacedDigit())
                Text("· \(ctrl.answeredCount) answered")
                    .font(.subheadline.monospacedDigit())
                    .foregroundStyle(Theme.textSecondary)
                Spacer()
                if let due = detail.summary.dueMs, detail.summary.isOpen {
                    let now = Int64(Date().timeIntervalSince1970 * 1000)
                    let overdue = detail.summary.isOverdue(nowMs: now)
                    Text(TaskDue.text(dueMs: due, nowMs: now))
                        .font(.caption.weight(overdue ? .semibold : .regular))
                        .foregroundStyle(overdue ? Theme.error : Theme.textSecondary)
                }
            }
            ProgressView(value: Double(ctrl.answeredCount), total: Double(max(1, detail.items.count)))
                .tint(Theme.accent)
            if !detail.summary.source.isEmpty {
                Text(detail.summary.source)
                    .font(.caption)
                    .foregroundStyle(Theme.textSecondary)
            }
            if let revised = detail.summary.revisedLine {
                Label(revised, systemImage: "arrow.uturn.backward")
                    .font(.footnote)
                    .foregroundStyle(Theme.textPrimary)
                    .fixedSize(horizontal: false, vertical: true)
            }
            TaskClaimBar(task: detail.summary, handOff: { showHandoff = true }) { ctrl.setClaim($0) }
            if detail.summary.canReturn {
                Button { showReturn = true } label: {
                    Label("Return for revision", systemImage: "arrow.uturn.backward")
                        .font(.footnote.weight(.medium))
                        .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .foregroundStyle(Theme.accent)
                .disabled(ctrl.sending)
                .accessibilityIdentifier("task-return")
            }
            if let returned = detail.summary.returned {
                Label("Returned for revision by \(returned.by): \(returned.reason)", systemImage: "arrow.uturn.backward")
                    .font(.footnote)
                    .foregroundStyle(Theme.textPrimary)
                    .fixedSize(horizontal: false, vertical: true)
                if detail.summary.successor != nil {
                    Text("A revised task has been posted.")
                        .font(.footnote)
                        .foregroundStyle(Theme.textSecondary)
                }
            }
            if !detail.summary.isOpen {
                Label("This task is \(TaskSummaryRow.stateText(detail.summary).lowercased()): answers can't change.",
                      systemImage: "lock")
                    .font(.footnote)
                    .foregroundStyle(Theme.textSecondary)
            }
            if let notice = detail.summary.notice {
                Label(notice, systemImage: "exclamationmark.triangle")
                    .font(.footnote)
                    .foregroundStyle(Theme.attention)
            }
        }
    }

    private func itemScreen(_ ctrl: TaskController, _ detail: TaskDetail) -> some View {
        VStack(spacing: 0) {
            ScrollView {
                VStack(alignment: .leading, spacing: Theme.Spacing.lg) {
                    header(ctrl, detail)
                    if let item = ctrl.currentItem {
                        if let prompt = item.displayPrompt {
                            Text(prompt)
                                .font(.title3.weight(.semibold))
                                .foregroundStyle(Theme.textPrimary)
                                .fixedSize(horizontal: false, vertical: true)
                        }
                        // A closed approval still opens its file; its buttons lock on their own.
                        let isApprove = if case .approve = item.content { true } else { false }
                        itemBody(ctrl, item)
                            .id(item.id)
                            .disabled(ctrl.sending || (!ctrl.isOpen && !isApprove))
                    }
                    if let error = ctrl.sendError {
                        Label(error, systemImage: "exclamationmark.triangle.fill")
                            .font(.footnote)
                            .foregroundStyle(Theme.error)
                    }
                }
                .padding(Theme.Spacing.lg)
                .frame(maxWidth: 720, alignment: .leading)
                .frame(maxWidth: .infinity)
            }
            .scrollDismissesKeyboard(.interactively)
            navigationBar(ctrl, detail)
        }
        .task(id: ctrl.index) { await ctrl.loadImages(around: ctrl.index) }
    }

    @ViewBuilder
    private func itemBody(_ ctrl: TaskController, _ item: TaskItem) -> some View {
        let n = ctrl.index
        let submit: (JSONValue) async -> Bool = { await ctrl.submit($0) }
        switch item.content {
        case let .pick(options, multiple):
            TaskPickView(n: n, options: options, multiple: multiple, answer: ctrl.answer(for: item),
                         sending: ctrl.sending, image: { ctrl.image(n, slot: $0) },
                         failed: { ctrl.imageFailed(n, slot: $0) }, submit: submit)
        case let .compare(a, b):
            TaskCompareView(a: a, b: b, answer: ctrl.answer(for: item),
                            image: { ctrl.image(n, slot: $0) }, failed: { ctrl.imageFailed(n, slot: $0) },
                            submit: submit)
        case let .form(fields):
            TaskFormView(fields: fields, answer: ctrl.answer(for: item), sending: ctrl.sending, submit: submit)
        case let .approve(file, result):
            TaskApproveView(n: n, file: file, result: result, answer: ctrl.answer(for: item),
                            controller: ctrl, submit: submit)
        case .swipe, .unknown:
            TaskUnsupportedView()
        }
    }

    private func navigationBar(_ ctrl: TaskController, _ detail: TaskDetail) -> some View {
        HStack {
            Button {
                ctrl.sendError = nil
                ctrl.index = max(0, ctrl.index - 1)
            } label: {
                Label("Previous", systemImage: "chevron.left")
            }
            .disabled(ctrl.index == 0 || ctrl.sending)
            .keyboardShortcut(.leftArrow, modifiers: .command)
            Spacer()
            if ctrl.sending { ProgressView().controlSize(.small) }
            Spacer()
            Button {
                ctrl.sendError = nil
                if ctrl.index + 1 < detail.items.count {
                    ctrl.index += 1
                } else if ctrl.answeredCount == detail.items.count {
                    ctrl.showingDone = true
                }
            } label: {
                Label("Next", systemImage: "chevron.right").labelStyle(TrailingIconLabelStyle())
            }
            .disabled(ctrl.sending || (ctrl.index + 1 >= detail.items.count && ctrl.answeredCount < detail.items.count))
            .keyboardShortcut(.rightArrow, modifiers: .command)
        }
        .font(.subheadline.weight(.semibold))
        .padding(.horizontal, Theme.Spacing.lg)
        .padding(.vertical, Theme.Spacing.md)
        .background(.bar)
    }

    private func doneView(_ ctrl: TaskController, _ detail: TaskDetail) -> some View {
        VStack(spacing: Theme.Spacing.md) {
            Spacer()
            Image(systemName: "checkmark.circle.fill")
                .font(.system(size: Theme.fixed(52)))
                .foregroundStyle(Theme.live)
            Text(detail.items.count == 1 ? "Answered" : "All \(detail.items.count) answered")
                .font(.title2.weight(.semibold))
            Text([detail.summary.source, detail.summary.title].filter { !$0.isEmpty }.joined(separator: " · "))
                .font(.subheadline)
                .foregroundStyle(Theme.textSecondary)
                .multilineTextAlignment(.center)
            Button("Done") { dismiss() }
                .buttonStyle(StyrmanPrimaryButtonStyle())
                .padding(.top, Theme.Spacing.sm)
            Button {
                ctrl.goThroughAgain()
            } label: {
                Label(detail.summary.isOpen ? "Go through again to change answers" : "Look through the answers",
                      systemImage: "arrow.counterclockwise")
                    .font(.subheadline.weight(.medium))
            }
            .buttonStyle(.plain)
            .foregroundStyle(Theme.accent)
            Spacer()
        }
        .padding(24)
        .frame(maxWidth: .infinity, maxHeight: .infinity)
    }
}

private struct TrailingIconLabelStyle: LabelStyle {
    func makeBody(configuration: Configuration) -> some View {
        HStack(spacing: 4) {
            configuration.title
            configuration.icon
        }
    }
}

/// A task type or item this app doesn't know yet.
struct TaskUnsupportedView: View {
    var body: some View {
        ContentUnavailableView(
            "Open it on the Mac or update the app",
            systemImage: "arrow.down.app",
            description: Text("This version of Styrman can't show this kind of task yet.")
        )
    }
}

// MARK: - Images

/// One in-memory task image, or a placeholder while it loads.
private struct TaskImage: View {
    let image: TaskPlatformImage?
    let failed: Bool
    var height: CGFloat = 220

    var body: some View {
        Group {
            if let image {
                Image(taskImage: image)
                    .resizable()
                    .scaledToFit()
                    .frame(maxWidth: .infinity, maxHeight: height)
            } else if failed {
                Label("Image not available", systemImage: "photo.badge.exclamationmark")
                    .font(.caption)
                    .foregroundStyle(Theme.textSecondary)
                    .frame(maxWidth: .infinity, minHeight: 80)
            } else {
                ProgressView().frame(maxWidth: .infinity, minHeight: height / 2)
            }
        }
        .background(Theme.bubble.opacity(0.5), in: RoundedRectangle(cornerRadius: 8, style: .continuous))
        .clipShape(RoundedRectangle(cornerRadius: 8, style: .continuous))
    }
}

// MARK: - Pick

struct TaskPickView: View {
    let n: Int
    let options: [TaskOption]
    let multiple: Bool
    let answer: JSONValue?
    let sending: Bool
    let image: (Int) -> TaskPlatformImage?
    let failed: (Int) -> Bool
    let submit: (JSONValue) async -> Bool

    @State private var selected: [String] = []

    var body: some View {
        VStack(alignment: .leading, spacing: Theme.Spacing.sm) {
            Text(multiple ? "Choose one or more" : "Choose one")
                .font(.caption)
                .foregroundStyle(Theme.textSecondary)
            ForEach(Array(options.enumerated()), id: \.offset) { slot, option in
                Button {
                    toggle(option.id)
                } label: {
                    optionRow(slot: slot, option: option, on: selected.contains(option.id))
                }
                .buttonStyle(.plain)
                .accessibilityAddTraits(selected.contains(option.id) ? .isSelected : [])
            }
            if multiple {
                Button {
                    Task {
                        if let v = TaskAnswerValue.pick(ordered, multiple: true) { _ = await submit(v) }
                    }
                } label: {
                    Text(answer == nil ? "Submit" : "Save").frame(maxWidth: .infinity)
                }
                .buttonStyle(StyrmanPrimaryButtonStyle(fullWidth: true))
                .disabled(selected.isEmpty || sending)
                .keyboardShortcut(.return, modifiers: .command)
                .padding(.top, Theme.Spacing.sm)
            }
        }
        .onAppear { selected = TaskAnswerValue.pickedIds(answer) }
    }

    /// The chosen ids in the options' order.
    private var ordered: [String] { options.map(\.id).filter { selected.contains($0) } }

    private func toggle(_ id: String) {
        if multiple {
            if let i = selected.firstIndex(of: id) { selected.remove(at: i) } else { selected.append(id) }
        } else {
            selected = [id]
            // One choice answers right away, like a swipe; going back changes it.
            Task {
                guard let v = TaskAnswerValue.pick([id], multiple: false) else { return }
                if await submit(v) == false { selected = TaskAnswerValue.pickedIds(answer) }
            }
        }
    }

    private func optionRow(slot: Int, option: TaskOption, on: Bool) -> some View {
        HStack(alignment: .center, spacing: Theme.Spacing.md) {
            Image(systemName: multiple ? (on ? "checkmark.square.fill" : "square")
                                       : (on ? "largecircle.fill.circle" : "circle"))
                .font(.title3)
                .foregroundStyle(on ? Theme.accent : Theme.textSecondary)
            VStack(alignment: .leading, spacing: Theme.Spacing.sm) {
                if option.hasImage {
                    TaskImage(image: image(slot), failed: failed(slot), height: 180)
                }
                if let text = option.displayText {
                    Text(text)
                        .font(.body)
                        .foregroundStyle(Theme.textPrimary)
                        .multilineTextAlignment(.leading)
                } else if !option.hasImage {
                    Text(option.id).font(.body).foregroundStyle(Theme.textSecondary)
                }
            }
            Spacer(minLength: 0)
        }
        .padding(Theme.Spacing.md)
        .frame(maxWidth: .infinity, alignment: .leading)
        .styrmanCard(accentBar: on ? Theme.accent : nil)
        .contentShape(Rectangle())
    }
}

// MARK: - Compare

struct TaskCompareView: View {
    @Environment(\.horizontalSizeClass) private var sizeClass
    let a: TaskOption
    let b: TaskOption
    let answer: JSONValue?
    let image: (Int) -> TaskPlatformImage?
    let failed: (Int) -> Bool
    let submit: (JSONValue) async -> Bool

    var body: some View {
        let chosen = TaskAnswerValue.compareChoice(answer)
        VStack(spacing: Theme.Spacing.md) {
            if sizeClass == .compact {
                VStack(spacing: Theme.Spacing.md) { sides(chosen) }
            } else {
                HStack(alignment: .top, spacing: Theme.Spacing.md) { sides(chosen) }
            }
            HStack(spacing: Theme.Spacing.sm) {
                choiceButton("A", .a, chosen).keyboardShortcut("a", modifiers: [])
                choiceButton("Same", .same, chosen).keyboardShortcut("s", modifiers: [])
                choiceButton("B", .b, chosen).keyboardShortcut("b", modifiers: [])
            }
        }
    }

    @ViewBuilder
    private func sides(_ chosen: TaskAnswerValue.CompareChoice?) -> some View {
        side("A", a, slot: 0, on: chosen == .a)
        side("B", b, slot: 1, on: chosen == .b)
    }

    private func side(_ name: String, _ option: TaskOption, slot: Int, on: Bool) -> some View {
        Button {
            Task { _ = await submit(TaskAnswerValue.compare(slot == 0 ? .a : .b)) }
        } label: {
            VStack(alignment: .leading, spacing: Theme.Spacing.sm) {
                Text(name)
                    .font(.headline)
                    .foregroundStyle(on ? Theme.accent : Theme.textSecondary)
                if option.hasImage {
                    TaskImage(image: image(slot), failed: failed(slot), height: 260)
                }
                if let text = option.displayText {
                    Text(text)
                        .foregroundStyle(Theme.textPrimary)
                        .multilineTextAlignment(.leading)
                        .fixedSize(horizontal: false, vertical: true)
                }
            }
            .padding(Theme.Spacing.md)
            .frame(maxWidth: .infinity, alignment: .leading)
            .styrmanCard(accentBar: on ? Theme.accent : nil)
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityLabel("\(name): \(option.displayText ?? "image")")
        .accessibilityAddTraits(on ? .isSelected : [])
    }

    private func choiceButton(_ title: String, _ choice: TaskAnswerValue.CompareChoice,
                              _ chosen: TaskAnswerValue.CompareChoice?) -> some View {
        Button {
            Task { _ = await submit(TaskAnswerValue.compare(choice)) }
        } label: {
            Label(title, systemImage: chosen == choice ? "checkmark.circle.fill" : "circle")
                .frame(maxWidth: .infinity)
        }
        .buttonStyle(StyrmanSecondaryButtonStyle(fullWidth: true))
    }
}

// MARK: - Form

struct TaskFormView: View {
    let fields: [TaskField]
    let answer: JSONValue?
    let sending: Bool
    let submit: (JSONValue) async -> Bool

    @State private var draft = TaskFormDraft()
    /// Fields edited so far: "Required" shows in red only once touched (or after Submit).
    @State private var touched: Set<String> = []
    @State private var tried = false

    var body: some View {
        let outcome = TaskFormValidator.validate(fields, draft)
        VStack(alignment: .leading, spacing: Theme.Spacing.lg) {
            ForEach(fields) { field in
                VStack(alignment: .leading, spacing: 6) {
                    HStack(spacing: 2) {
                        Text(field.label).font(.subheadline.weight(.semibold))
                        if field.required {
                            Text("*").foregroundStyle(Theme.error).accessibilityLabel("required")
                        }
                    }
                    input(field)
                    if let error = outcome.errors[field.id] {
                        let loud = tried || touched.contains(field.id) || error != "Required"
                        Text(error)
                            .font(.caption)
                            .foregroundStyle(loud ? Theme.error : Theme.textSecondary)
                    }
                }
            }
            Button {
                tried = true
                guard let value = outcome.answer else { return }
                Task { _ = await submit(value) }
            } label: {
                Text(answer == nil ? "Submit" : "Save").frame(maxWidth: .infinity)
            }
            .buttonStyle(StyrmanPrimaryButtonStyle(fullWidth: true))
            .disabled(outcome.answer == nil || sending)
            .keyboardShortcut(.return, modifiers: .command)
        }
        .onAppear { draft = TaskFormDraft(fields: fields, answer: answer) }
    }

    @ViewBuilder
    private func input(_ field: TaskField) -> some View {
        switch field.kind {
        case .text:
            TextField("Answer", text: textBinding(field.id), axis: .vertical)
                .lineLimit(1...6)
                .textFieldStyle(.roundedBorder)
        case .number:
            TextField("Number", text: textBinding(field.id))
                #if !os(macOS)
                .keyboardType(.decimalPad)
                #endif
                .textFieldStyle(.roundedBorder)
        case .choice(let options):
            Picker(field.label, selection: Binding(
                get: { draft.choice[field.id] ?? "" },
                set: { draft.choice[field.id] = $0.isEmpty ? nil : $0; touched.insert(field.id) }
            )) {
                Text("Choose…").tag("")
                ForEach(options, id: \.self) { Text($0).tag($0) }
            }
            .pickerStyle(.menu)
            .labelsHidden()
        case .yesNo:
            Picker(field.label, selection: Binding(
                get: { draft.yesNo[field.id].map { $0 ? 1 : 0 } ?? -1 },
                set: { draft.yesNo[field.id] = $0 < 0 ? nil : $0 == 1; touched.insert(field.id) }
            )) {
                if !field.required || draft.yesNo[field.id] == nil { Text("—").tag(-1) }
                Text("Yes").tag(1)
                Text("No").tag(0)
            }
            .pickerStyle(.segmented)
            .labelsHidden()
        case .unknown:
            Text("Update the app to answer this field.")
                .font(.caption)
                .foregroundStyle(Theme.textSecondary)
        }
    }

    private func textBinding(_ id: String) -> Binding<String> {
        Binding(
            get: { draft.text[id] ?? "" },
            set: { draft.text[id] = $0; touched.insert(id) }
        )
    }
}

// MARK: - Approve

struct TaskApproveView: View {
    @Environment(\.textSizing) private var textSizing
    let n: Int
    let file: String?
    let result: TaskResultRef?
    let answer: JSONValue?
    let controller: TaskController
    let submit: (JSONValue) async -> Bool

    @State private var comment = ""
    @State private var showPreview = false
    @State private var triedChanges = false

    /// The earlier comment is prefilled only when it asked for changes.
    private var prefill: String {
        TaskAnswerValue.commentPrefill(answer)
    }

    private var fileName: String {
        if let file, !file.isEmpty { return (file as NSString).lastPathComponent }
        if let result { return "Result, version \(result.version)" }
        return "File"
    }

    var body: some View {
        let previous = TaskAnswerValue.decision(answer)
        VStack(alignment: .leading, spacing: Theme.Spacing.lg) {
            Button {
                Task {
                    await controller.loadAttachment(item: n)
                    if controller.attachment?.item == n { showPreview = true }
                }
            } label: {
                HStack(spacing: Theme.Spacing.md) {
                    Image(systemName: "doc.text.magnifyingglass")
                        .font(.title2)
                        .foregroundStyle(Theme.accent)
                    VStack(alignment: .leading, spacing: 2) {
                        Text(fileName).font(.subheadline.weight(.semibold)).foregroundStyle(Theme.textPrimary)
                        Text("Open to review").font(.caption).foregroundStyle(Theme.textSecondary)
                    }
                    Spacer()
                    if controller.attachmentLoading { ProgressView() } else {
                        Image(systemName: "chevron.right").foregroundStyle(.tertiary)
                    }
                }
                .padding(Theme.Spacing.md)
                .styrmanCard()
            }
            .buttonStyle(.plain)

            if let decision = previous?.0 {
                Label(decision == .approve ? "You approved this" : "You requested changes",
                      systemImage: decision == .approve ? "checkmark.seal.fill" : "arrow.uturn.backward.circle")
                    .font(.footnote)
                    .foregroundStyle(Theme.textSecondary)
            }

            Group {
            VStack(alignment: .leading, spacing: 6) {
                Text("Comment").font(.subheadline.weight(.semibold))
                TextField("Optional for Approve, needed for Request changes", text: $comment, axis: .vertical)
                    .lineLimit(2...6)
                    .textFieldStyle(.roundedBorder)
                if triedChanges && comment.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                    Text("Say what should change")
                        .font(.caption)
                        .foregroundStyle(Theme.error)
                }
            }

            HStack(spacing: Theme.Spacing.sm) {
                Button {
                    triedChanges = true
                    guard let v = TaskAnswerValue.approve(.requestChanges, comment: comment) else { return }
                    Task { _ = await submit(v) }
                } label: {
                    Label("Request changes", systemImage: "arrow.uturn.backward").frame(maxWidth: .infinity)
                }
                .buttonStyle(StyrmanSecondaryButtonStyle(fullWidth: true))
                Button {
                    // Only a comment typed for this decision: not the one carried over
                    // from an earlier request for changes.
                    let typed = TaskAnswerValue.approveComment(comment, prefill: prefill)
                    guard let v = TaskAnswerValue.approve(.approve, comment: typed) else { return }
                    Task { _ = await submit(v) }
                } label: {
                    Label("Approve", systemImage: "checkmark").frame(maxWidth: .infinity)
                }
                .buttonStyle(StyrmanPrimaryButtonStyle(fullWidth: true))
            }
            }
            .disabled(!controller.isOpen)
        }
        .onAppear { comment = prefill }
        .sheet(isPresented: $showPreview) {
            if let a = controller.attachment, a.item == n {
                TaskAttachmentPreview(name: fileName, data: a.data, mime: a.mime)
                    .carryingTextSize(textSizing)
                    .macSheet(width: 720, height: 760)
            }
        }
    }
}

/// Shows an approval's file from memory: PDFs, images and text in place; anything
/// else (and these too) through the share sheet.
struct TaskAttachmentPreview: View {
    @Environment(\.dismiss) private var dismiss
    let name: String
    let data: Data
    let mime: String?

    @State private var sharing = false

    private var type: UTType {
        if let mime, let t = UTType(mimeType: mime.split(separator: ";").first.map(String.init) ?? mime) { return t }
        if let t = UTType(filenameExtension: (name as NSString).pathExtension) { return t }
        return .data
    }

    var body: some View {
        NavigationStack {
            Group {
                if type.conforms(to: .pdf), let doc = PDFDocument(data: data) {
                    TaskPDFView(document: doc)
                } else if type.conforms(to: .image), let image = TaskPlatformImage(data: data) {
                    ScrollView([.horizontal, .vertical]) {
                        Image(taskImage: image).resizable().scaledToFit().frame(maxWidth: 1200)
                    }
                } else if type.conforms(to: .text), let text = String(data: data, encoding: .utf8) {
                    ScrollView {
                        Text(text)
                            .font(.system(.footnote, design: .monospaced))
                            .textSelection(.enabled)
                            .frame(maxWidth: .infinity, alignment: .leading)
                            .padding()
                    }
                } else {
                    ContentUnavailableView {
                        Label(name, systemImage: "doc")
                    } description: {
                        Text("This file can't be shown here. Share it to open it in another app.")
                    } actions: {
                        Button("Share…") { sharing = true }
                    }
                }
            }
            .navigationTitle(name)
            .taskInlineTitle()
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Close") { dismiss() }.keyboardShortcut(.cancelAction)
                }
                ToolbarItem(placement: .primaryAction) {
                    Button { sharing = true } label: { Image(systemName: "square.and.arrow.up") }
                        .accessibilityLabel("Share")
                }
            }
            #if os(macOS)
            .background(TaskSharePicker(isPresented: $sharing, data: data, name: name, type: type))
            #else
            .sheet(isPresented: $sharing) {
                TaskShareSheet(data: data, name: name, type: type)
            }
            #endif
        }
    }
}

#if os(macOS)
private struct TaskPDFView: NSViewRepresentable {
    let document: PDFDocument

    func makeNSView(context: Context) -> PDFView {
        let v = PDFView()
        v.autoScales = true
        v.document = document
        return v
    }

    func updateNSView(_ nsView: PDFView, context: Context) {
        if nsView.document !== document { nsView.document = document }
    }
}

/// The system share picker over in-memory bytes (nothing written by the app),
/// shown from an invisible anchor when `isPresented` turns on.
private struct TaskSharePicker: NSViewRepresentable {
    @Binding var isPresented: Bool
    let data: Data
    let name: String
    let type: UTType

    func makeNSView(context: Context) -> NSView { NSView() }

    func updateNSView(_ view: NSView, context: Context) {
        guard isPresented else { return }
        let provider = NSItemProvider()
        provider.suggestedName = name
        let bytes = data
        provider.registerDataRepresentation(forTypeIdentifier: type.identifier, visibility: .all) { done in
            done(bytes, nil)
            return nil
        }
        DispatchQueue.main.async {
            isPresented = false
            NSSharingServicePicker(items: [provider]).show(relativeTo: view.bounds, of: view, preferredEdge: .minY)
        }
    }
}
#else
private struct TaskPDFView: UIViewRepresentable {
    let document: PDFDocument

    func makeUIView(context: Context) -> PDFView {
        let v = PDFView()
        v.autoScales = true
        v.document = document
        return v
    }

    func updateUIView(_ uiView: PDFView, context: Context) {
        if uiView.document !== document { uiView.document = document }
    }
}

/// The system share sheet over in-memory bytes (nothing written by the app).
struct TaskShareSheet: UIViewControllerRepresentable {
    let data: Data
    let name: String
    let type: UTType

    func makeUIViewController(context: Context) -> UIActivityViewController {
        let provider = NSItemProvider()
        provider.suggestedName = name
        let bytes = data
        provider.registerDataRepresentation(forTypeIdentifier: type.identifier, visibility: .all) { done in
            done(bytes, nil)
            return nil
        }
        return UIActivityViewController(activityItems: [provider], applicationActivities: nil)
    }

    func updateUIViewController(_ uiViewController: UIActivityViewController, context: Context) {}
}
#endif
