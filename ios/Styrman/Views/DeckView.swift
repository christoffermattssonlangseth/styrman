// Card deck: fast swipe-to-label image review (see docs/card-deck.md).
// Preloads all images into memory only (no disk cache), drops them on close,
// and posts answers asynchronously with an in-memory retry queue.

import SwiftUI
import UIKit

enum DeckSwipeDirection: Equatable {
    case right
    case left
    case up
}

/// Manages one open deck's in-memory images, swipe state, undo history, and
/// asynchronous answer retry queue.
@MainActor
@Observable
final class DeckController {
    let deckId: String
    private(set) var detail: DeckDetail?
    private(set) var items: [DeckItem] = []
    private(set) var currentIndex: Int = 0
    private(set) var history: [Int] = []

    /// Loading state for the initial detail + all-images preload.
    private(set) var isLoading: Bool = true
    private(set) var loadedImages: Int = 0
    private(set) var totalImages: Int = 0
    private(set) var loadError: String?

    /// In-memory only image buffers. Cleared on close / deinit.
    private(set) var cropImages: [Int: UIImage] = [:]
    private(set) var contextImages: [Int: UIImage] = [:]

    /// Whether the current card is showing its context image instead of the crop.
    var showingContext: Bool = false

    /// In-memory retry queue for answers that haven't been acknowledged yet.
    private(set) var pendingAnswers: [(itemId: String, label: String)] = []
    private(set) var retrying: Bool = false
    @ObservationIgnored private var drainTask: Task<Void, Never>?
    @ObservationIgnored private var preloadTask: Task<Void, Never>?
    @ObservationIgnored private weak var connection: DaemonConnection?
    @ObservationIgnored private let isFixture: Bool
    /// A swipe task opened from the task queue: loads, fetches images and answers
    /// through `/v1/tasks` (which also serves legacy decks) instead of `/v1/decks`.
    @ObservationIgnored private let viaTasks: Bool

    init(deckId: String, connection: DaemonConnection?, viaTasks: Bool = false) {
        self.deckId = deckId
        self.connection = connection
        self.isFixture = false
        self.viaTasks = viaTasks
    }

    /// Deterministic fixture initializer (already loaded, no network).
    init(
        fixtureDetail: DeckDetail,
        cropImages: [Int: UIImage],
        contextImages: [Int: UIImage] = [:],
        startIndex: Int? = nil,
        pendingCount: Int = 0
    ) {
        self.deckId = fixtureDetail.id
        self.detail = fixtureDetail
        self.items = fixtureDetail.items
        self.cropImages = cropImages
        self.contextImages = contextImages
        let total = cropImages.count + contextImages.count
        self.totalImages = total
        self.loadedImages = total
        self.isLoading = false
        self.isFixture = true
        self.viaTasks = false
        if let startIndex {
            self.currentIndex = min(max(0, startIndex), fixtureDetail.items.count)
        } else {
            self.currentIndex = fixtureDetail.firstUnansweredIndex
        }
        if pendingCount > 0 {
            self.pendingAnswers = (0..<pendingCount).map { ("pending-\($0)", "real") }
        }
    }

    var currentItem: DeckItem? {
        items.indices.contains(currentIndex) ? items[currentIndex] : nil
    }

    var nextItem: DeckItem? {
        guard let nextIdx = nextUnansweredIndex(after: currentIndex) else { return nil }
        return items[nextIdx]
    }

    var isDone: Bool {
        detail != nil && !isLoading && currentItem == nil
    }

    var answeredCount: Int {
        items.filter(\.isAnswered).count
    }

    var totalCount: Int {
        items.isEmpty ? (detail?.total ?? 0) : items.count
    }

    var progressFraction: Double {
        guard totalCount > 0 else { return 0 }
        return Double(answeredCount) / Double(totalCount)
    }

    var loadProgressFraction: Double {
        guard totalImages > 0 else { return 0 }
        return Double(loadedImages) / Double(totalImages)
    }

    var canUndo: Bool {
        !history.isEmpty || currentIndex > 0
    }

    /// Going through a finished deck again to change answers: every card in turn,
    /// showing its current answer; a swipe replaces it.
    private(set) var reviewing = false
    /// The last swipe, for the "Real · Undo" bar under the card.
    private(set) var lastSwipe: (label: String, serial: Int)?
    private var swipeSerial = 0

    func startReview() {
        reviewing = true
        history = []
        showingContext = false
        currentIndex = 0
        lastSwipe = nil
    }

    func clearLastSwipe(_ serial: Int) {
        if lastSwipe?.serial == serial { lastSwipe = nil }
    }

    var hasUnsentAnswers: Bool {
        !pendingAnswers.isEmpty
    }

    func image(for item: DeckItem, context: Bool) -> UIImage? {
        if context, let ctx = contextImages[item.n] {
            return ctx
        }
        return cropImages[item.n]
    }

    /// Loads `DeckDetail` and downloads all crop + context images in parallel into memory.
    func load(initialDetail: DeckDetail? = nil) async {
        guard !isFixture else { return }
        guard let connection else {
            loadError = "Not connected to a Mac."
            isLoading = false
            return
        }
        isLoading = true
        loadError = nil
        loadedImages = 0
        totalImages = 0
        do {
            let fetched: DeckDetail
            if let initialDetail {
                fetched = initialDetail
            } else {
                fetched = viaTasks
                    ? try await connection.fetchTask(deckId).asDeckDetail
                    : try await connection.fetchDeck(deckId)
            }
            self.detail = fetched
            self.items = fetched.items
            self.currentIndex = fetched.firstUnansweredIndex
            self.showingContext = false

            // Build the list of all images to fetch up front (crop + optional context).
            var jobs: [(n: Int, context: Bool)] = []
            jobs.reserveCapacity(fetched.items.count * 2)
            for item in fetched.items {
                jobs.append((item.n, false))
                if item.hasContext {
                    jobs.append((item.n, true))
                }
            }
            self.totalImages = jobs.count

            if !jobs.isEmpty {
                await preloadAll(jobs: jobs, connection: connection)
            }
            self.isLoading = false
        } catch {
            self.loadError = error.localizedDescription
            self.isLoading = false
        }
    }

    private func preloadAll(jobs: [(n: Int, context: Bool)], connection: DaemonConnection) async {
        let deckId = self.deckId
        let viaTasks = self.viaTasks
        let maxConcurrent = 8
        await withTaskGroup(of: (Int, Bool, UIImage?).self) { group in
            var nextJob = 0
            func enqueueOne() {
                guard nextJob < jobs.count else { return }
                let job = jobs[nextJob]
                nextJob += 1
                group.addTask {
                    guard !Task.isCancelled else { return (job.n, job.context, nil) }
                    do {
                        let data = viaTasks
                            ? try await connection.fetchTaskAsset(deckId, item: job.n, slot: job.context ? 1 : 0).data
                            : try await connection.fetchDeckImage(deckId, item: job.n, context: job.context)
                        let img = UIImage(data: data)
                        return (job.n, job.context, img)
                    } catch {
                        return (job.n, job.context, nil)
                    }
                }
            }

            for _ in 0..<min(maxConcurrent, jobs.count) {
                enqueueOne()
            }

            for await (n, isContext, img) in group {
                if let img {
                    if isContext {
                        self.contextImages[n] = img
                    } else {
                        self.cropImages[n] = img
                    }
                }
                self.loadedImages += 1
                enqueueOne()
            }
        }
    }

    func commit(_ direction: DeckSwipeDirection) {
        guard let detail, let item = currentItem else { return }
        let label: String? = switch direction {
        case .right: detail.labels.right
        case .left: detail.labels.left
        case .up: detail.labels.up
        }
        guard let label else { return }

        items[currentIndex].label = label
        history.append(currentIndex)
        showingContext = false
        currentIndex = reviewing
            ? currentIndex + 1
            : nextUnansweredIndex(after: currentIndex) ?? items.count
        swipeSerial += 1
        lastSwipe = (label, swipeSerial)

        enqueueAnswer(itemId: item.id, label: label)
        updateLocalSummary()
    }

    func undo() {
        let targetIndex: Int?
        if let popped = history.popLast() {
            targetIndex = popped
        } else if currentIndex > 0 {
            targetIndex = currentIndex - 1
        } else {
            targetIndex = nil
        }
        guard let idx = targetIndex, items.indices.contains(idx) else { return }

        let itemId = items[idx].id
        items[idx].label = nil
        currentIndex = idx
        showingContext = false
        lastSwipe = nil

        enqueueAnswer(itemId: itemId, label: "unset")
        updateLocalSummary()
    }

    func toggleContext() {
        guard let item = currentItem, item.hasContext else { return }
        showingContext.toggle()
    }

    /// Drops all in-memory images immediately when the deck closes.
    func closeAndReleaseImages() {
        preloadTask?.cancel()
        preloadTask = nil
        cropImages.removeAll(keepingCapacity: false)
        contextImages.removeAll(keepingCapacity: false)
        if let connection {
            Task { await connection.refreshDecks() }
        }
    }

    private func nextUnansweredIndex(after index: Int) -> Int? {
        guard !items.isEmpty else { return nil }
        for i in (index + 1)..<items.count where !items[i].isAnswered {
            return i
        }
        return nil
    }

    private func enqueueAnswer(itemId: String, label: String) {
        guard !isFixture else { return }
        pendingAnswers.append((itemId, label))
        startDrainingIfNeeded()
    }

    private func startDrainingIfNeeded() {
        guard drainTask == nil, !pendingAnswers.isEmpty else { return }
        drainTask = Task { [weak self] in
            var backoffSeconds: Double = 1
            while let self, !self.pendingAnswers.isEmpty {
                let next = self.pendingAnswers[0]
                guard let connection = self.connection else { break }
                do {
                    if self.viaTasks {
                        _ = try await connection.postTaskAnswer(self.deckId, itemId: next.itemId,
                                                                answer: TaskAnswerValue.swipe(next.label))
                    } else {
                        _ = try await connection.postDeckAnswer(self.deckId, itemId: next.itemId, label: next.label)
                    }
                    if !self.pendingAnswers.isEmpty {
                        self.pendingAnswers.removeFirst()
                    }
                    self.retrying = false
                    backoffSeconds = 1
                } catch {
                    self.retrying = true
                    try? await Task.sleep(for: .seconds(backoffSeconds))
                    backoffSeconds = min(backoffSeconds * 2, 8)
                }
            }
            self?.retrying = false
            self?.drainTask = nil
        }
    }

    private func updateLocalSummary() {
        guard let connection, let detail else { return }
        let answered = answeredCount
        let newState: DeckState = (answered >= totalCount && totalCount > 0) ? .done : .open
        let updated = DeckSummary(
            id: detail.id,
            title: detail.title,
            source: detail.source,
            folder: detail.folder,
            state: newState,
            answered: answered,
            total: totalCount,
            createdMs: detail.createdMs,
            labels: detail.labels
        )
        if let idx = connection.decks.firstIndex(where: { $0.id == detail.id }) {
            connection.decks[idx] = updated
        }
        if let idx = connection.humanTasks.firstIndex(where: { $0.id == detail.id }) {
            if connection.humanTasks[idx].answered != answered { connection.humanTasks[idx].answered = answered }
            if connection.humanTasks[idx].total != totalCount { connection.humanTasks[idx].total = totalCount }
            if connection.humanTasks[idx].state != newState { connection.humanTasks[idx].state = newState }
        }
    }
}

// MARK: - DeckView

struct DeckView: View {
    @Environment(DaemonConnection.self) private var connection
    @Environment(\.dismiss) private var dismiss
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @Environment(\.colorScheme) private var scheme

    let deckId: String
    let titleHint: String?
    var fixtureController: DeckController? = nil
    /// Non-zero drag offset for deterministic snapshot rendering of a mid-swipe card.
    var previewDrag: CGSize = .zero
    /// Opened from the task queue: talk to `/v1/tasks` (works for every swipe task).
    var viaTasks: Bool = false
    var initialDetail: DeckDetail? = nil

    @State private var controller: DeckController?
    @State private var sharing = DeckSharing()
    @State private var dragOffset: CGSize = .zero
    @State private var isAnimatingOut: Bool = false

    private let swipeThreshold: CGFloat = 90
    private let upThreshold: CGFloat = 85

    private var activeController: DeckController? {
        fixtureController ?? controller
    }

    var body: some View {
        NavigationStack {
            Group {
                if let ctrl = activeController {
                    deckBody(ctrl)
                } else {
                    loadingView(loaded: 0, total: 0, fraction: 0)
                }
            }
            .background(Theme.canvas.ignoresSafeArea())
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .topBarLeading) {
                    if let ctrl = activeController, !ctrl.isLoading, ctrl.loadError == nil {
                        // Spelled out, not just an arrow: it went unnoticed as an icon.
                        Button {
                            performUndo(ctrl)
                        } label: {
                            HStack(spacing: 4) {
                                Image(systemName: "arrow.uturn.backward")
                                Text("Undo")
                            }
                            .font(.subheadline.weight(.semibold))
                            .fixedSize()
                        }
                        .disabled(!ctrl.canUndo || isAnimatingOut)
                        .keyboardShortcut("z", modifiers: .command)
                        .accessibilityLabel("Undo the last answer")
                    }
                }
                ToolbarItem(placement: .principal) {
                    if let ctrl = activeController {
                        topCounter(ctrl)
                    } else if let titleHint {
                        Text(titleHint)
                            .font(.headline)
                    }
                }
                ToolbarItem(placement: .topBarTrailing) {
                    let shareTitle = activeController?.detail?.title ?? titleHint
                    Button {
                        guard let shareTitle else { return }
                        Task { await sharing.share(deckId, title: shareTitle, on: connection) }
                    } label: {
                        Image(systemName: "square.and.arrow.up")
                    }
                    .accessibilityLabel("Share link")
                    .disabled(sharing.busy || shareTitle == nil)
                }
                ToolbarItem(placement: .topBarTrailing) {
                    Button("Done") { dismiss() }
                        .keyboardShortcut(.cancelAction)
                }
            }
            .background {
                if let ctrl = activeController {
                    keyboardShortcuts(ctrl)
                }
            }
            .overlay(alignment: .bottom) {
                if let ctrl = activeController, let last = ctrl.lastSwipe {
                    undoBar(ctrl, label: last.label, serial: last.serial)
                }
            }
            #if !targetEnvironment(macCatalyst)
            // Shake to undo, as everywhere on iOS.
            .onReceive(NotificationCenter.default.publisher(for: .styrmanDeviceShaken)) { _ in
                if let ctrl = activeController { performUndo(ctrl) }
            }
            // Here the shake undoes: it isn't also a screen report.
            .onAppear { LooksWrong.shared.shakeTakers += 1 }
            .onDisappear { LooksWrong.shared.shakeTakers -= 1 }
            #endif
        }
        .modifier(DeckSharingPresentation(sharing: sharing, deckId: deckId, connection: connection))
        .task {
            if fixtureController != nil {
                if previewDrag != .zero {
                    dragOffset = previewDrag
                }
                return
            }
            if controller == nil {
                let ctrl = DeckController(deckId: deckId, connection: connection, viaTasks: viaTasks)
                controller = ctrl
                await ctrl.load(initialDetail: initialDetail)
            }
        }
        .onDisappear {
            controller?.closeAndReleaseImages()
        }
    }

    @ViewBuilder
    private func topCounter(_ ctrl: DeckController) -> some View {
        HStack(spacing: 6) {
            if ctrl.isLoading {
                Text(ctrl.detail?.title ?? titleHint ?? "Loading…")
                    .font(.subheadline.weight(.semibold))
                    .foregroundStyle(Theme.textPrimary)
            } else if ctrl.isDone {
                Text("\(ctrl.totalCount) of \(ctrl.totalCount)")
                    .font(.subheadline.weight(.semibold).monospacedDigit())
                    .foregroundStyle(Theme.textPrimary)
            } else if ctrl.totalCount > 0 {
                let position = min(ctrl.currentIndex + 1, ctrl.totalCount)
                Text("\(position) of \(ctrl.totalCount)")
                    .font(.subheadline.weight(.semibold).monospacedDigit())
                    .foregroundStyle(Theme.textPrimary)
            }

            if ctrl.hasUnsentAnswers {
                HStack(spacing: 4) {
                    Circle()
                        .fill(Theme.attention)
                        .frame(width: 7, height: 7)
                    Text("Not sent yet")
                        .font(.caption2.weight(.medium))
                        .foregroundStyle(Theme.attention)
                }
                .accessibilityLabel("Some answers not sent yet")
            }
        }
    }

    @ViewBuilder
    private func deckBody(_ ctrl: DeckController) -> some View {
        if ctrl.isLoading {
            loadingView(loaded: ctrl.loadedImages, total: ctrl.totalImages, fraction: ctrl.loadProgressFraction)
        } else if let error = ctrl.loadError {
            ContentUnavailableView {
                Label("Couldn't open deck", systemImage: "exclamationmark.triangle")
            } description: {
                Text(error)
            } actions: {
                Button("Try again") {
                    Task { await ctrl.load() }
                }
                .buttonStyle(StyrmanSecondaryButtonStyle())
            }
        } else if ctrl.isDone {
            doneView(ctrl)
        } else if let detail = ctrl.detail, let item = ctrl.currentItem {
            VStack(spacing: 0) {
                progressBar(fraction: ctrl.progressFraction)

                Spacer(minLength: Theme.Spacing.md)

                if ctrl.reviewing {
                    Text(item.label.map { "Answered: \($0)" } ?? "Not answered")
                        .font(.subheadline.weight(.semibold))
                        .foregroundStyle(Theme.textSecondary)
                        .padding(.bottom, Theme.Spacing.sm)
                }
                cardStack(ctrl: ctrl, detail: detail, current: item)
                    .padding(.horizontal, Theme.Spacing.lg)

                Spacer(minLength: Theme.Spacing.md)

                actionButtons(ctrl: ctrl, labels: detail.labels)
                    .padding(.horizontal, Theme.Spacing.lg)
                    .padding(.bottom, Theme.Spacing.lg)
            }
            .frame(maxWidth: 520)
            .frame(maxWidth: .infinity, maxHeight: .infinity)
        }
    }

    private func loadingView(loaded: Int, total: Int, fraction: Double) -> some View {
        VStack(spacing: Theme.Spacing.md) {
            Image(systemName: "square.stack.3d.up.fill")
                .font(.system(size: Theme.fixed(34)))
                .foregroundStyle(Theme.accent)

            Text("Loading cards…")
                .font(.headline)
                .foregroundStyle(Theme.textPrimary)

            if total > 0 {
                ProgressView(value: fraction)
                    .tint(Theme.accent)
                    .frame(maxWidth: 220)
                Text("\(loaded) of \(total) images")
                    .font(.caption.monospacedDigit())
                    .foregroundStyle(Theme.textSecondary)
            } else {
                ProgressView()
                    .tint(Theme.accent)
            }
        }
        .padding(24)
        .frame(maxWidth: .infinity, maxHeight: .infinity)
    }

    private func progressBar(fraction: Double) -> some View {
        GeometryReader { geo in
            ZStack(alignment: .leading) {
                Rectangle()
                    .fill(Theme.hairline)
                Rectangle()
                    .fill(Theme.accent)
                    .frame(width: geo.size.width * min(max(fraction, 0), 1))
                    .animation(reduceMotion ? nil : Theme.Motion.snappy, value: fraction)
            }
        }
        .frame(height: 3)
    }

    private func cardStack(ctrl: DeckController, detail: DeckDetail, current: DeckItem) -> some View {
        let activeOffset = previewDrag != .zero ? previewDrag : dragOffset
        let dragProgress = min(1, hypot(activeOffset.width, activeOffset.height) / swipeThreshold)

        return ZStack {
            // Next card already rendered underneath so swiping never waits.
            if let next = ctrl.nextItem {
                DeckCardFace(
                    item: next,
                    image: ctrl.image(for: next, context: false),
                    showingContext: false,
                    labels: detail.labels,
                    dragOffset: .zero,
                    threshold: swipeThreshold,
                    upThreshold: upThreshold,
                    onToggleContext: {}
                )
                .scaleEffect(reduceMotion ? 1.0 : (0.95 + 0.05 * dragProgress))
                .opacity(reduceMotion ? 0.0 : (0.65 + 0.35 * dragProgress))
                .allowsHitTesting(false)
            }

            // Current top card.
            DeckCardFace(
                item: current,
                image: ctrl.image(for: current, context: ctrl.showingContext),
                showingContext: ctrl.showingContext,
                labels: detail.labels,
                dragOffset: activeOffset,
                threshold: swipeThreshold,
                upThreshold: upThreshold,
                onToggleContext: { ctrl.toggleContext() }
            )
            .id(current.id)
            .offset(reduceMotion ? .zero : activeOffset)
            .rotationEffect(reduceMotion ? .zero : .degrees(Double(activeOffset.width) / 22.0))
            .opacity(isAnimatingOut && reduceMotion ? 0 : 1)
            .transition(reduceMotion ? .opacity : .identity)
            .gesture(
                DragGesture(minimumDistance: 8)
                    .onChanged { value in
                        guard !isAnimatingOut else { return }
                        dragOffset = value.translation
                    }
                    .onEnded { value in
                        guard !isAnimatingOut else { return }
                        if let dir = resolvedDirection(for: value.translation, hasUp: detail.labels.up != nil) {
                            commitSwipe(dir, ctrl: ctrl)
                        } else {
                            withAnimation(reduceMotion ? .easeOut(duration: 0.12) : Theme.Motion.snappy) {
                                dragOffset = .zero
                            }
                        }
                    }
            )
        }
    }

    private func actionButtons(ctrl: DeckController, labels: DeckLabels) -> some View {
        HStack(spacing: Theme.Spacing.md) {
            DeckActionButton(
                title: labels.left,
                symbol: "xmark",
                tint: Theme.error,
                disabled: isAnimatingOut
            ) {
                commitSwipe(.left, ctrl: ctrl)
            }

            if let up = labels.up {
                DeckActionButton(
                    title: up,
                    symbol: "arrow.up",
                    tint: Theme.textSecondary,
                    disabled: isAnimatingOut
                ) {
                    commitSwipe(.up, ctrl: ctrl)
                }
            }

            DeckActionButton(
                title: labels.right,
                symbol: "checkmark",
                tint: Theme.live,
                disabled: isAnimatingOut
            ) {
                commitSwipe(.right, ctrl: ctrl)
            }
        }
    }

    private func doneView(_ ctrl: DeckController) -> some View {
        VStack(spacing: Theme.Spacing.lg) {
            progressBar(fraction: 1)

            Spacer()

            VStack(spacing: Theme.Spacing.md) {
                Image(systemName: "checkmark.circle.fill")
                    .font(.system(size: Theme.fixed(52)))
                    .foregroundStyle(Theme.live)

                Text("All \(ctrl.totalCount) labelled")
                    .font(.title2.weight(.semibold))
                    .foregroundStyle(Theme.textPrimary)

                if let d = ctrl.detail {
                    Text("\(d.source) · \(d.title)")
                        .font(.subheadline)
                        .foregroundStyle(Theme.textSecondary)
                }

                if ctrl.hasUnsentAnswers {
                    HStack(spacing: 6) {
                        Circle()
                            .fill(Theme.attention)
                            .frame(width: 8, height: 8)
                        Text("Sending remaining answers…")
                            .font(.footnote)
                            .foregroundStyle(Theme.attention)
                    }
                    .padding(.top, 4)
                }

                HStack(spacing: Theme.Spacing.md) {
                    if ctrl.canUndo {
                        Button {
                            performUndo(ctrl)
                        } label: {
                            Label("Undo", systemImage: "arrow.uturn.backward")
                        }
                        .buttonStyle(StyrmanSecondaryButtonStyle())
                    }

                    Button("Done") { dismiss() }
                        .buttonStyle(StyrmanPrimaryButtonStyle())
                }
                .padding(.top, Theme.Spacing.sm)

                // Change any answer: every card again, with its current answer shown.
                Button {
                    withAnimation(reduceMotion ? nil : Theme.Motion.snappy) { ctrl.startReview() }
                } label: {
                    Label("Go through again to change answers", systemImage: "arrow.counterclockwise")
                        .font(.subheadline.weight(.medium))
                }
                .buttonStyle(.plain)
                .foregroundStyle(Theme.accent)
            }
            .padding(24)
            .frame(maxWidth: 360)
            .styrmanCard()

            Spacer()
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
    }

    /// Hidden keyboard-shortcut buttons for Mac Catalyst (→, ←, ↓/Space, Tab).
    @ViewBuilder
    private func keyboardShortcuts(_ ctrl: DeckController) -> some View {
        if let labels = ctrl.detail?.labels, !ctrl.isDone, !ctrl.isLoading {
            Group {
                Button("") { commitSwipe(.right, ctrl: ctrl) }
                    .keyboardShortcut(.rightArrow, modifiers: [])
                Button("") { commitSwipe(.left, ctrl: ctrl) }
                    .keyboardShortcut(.leftArrow, modifiers: [])
                if labels.up != nil {
                    Button("") { commitSwipe(.up, ctrl: ctrl) }
                        .keyboardShortcut(.downArrow, modifiers: [])
                    Button("") { commitSwipe(.up, ctrl: ctrl) }
                        .keyboardShortcut(.space, modifiers: [])
                }
                Button("") { ctrl.toggleContext() }
                    .keyboardShortcut(.tab, modifiers: [])
            }
            .opacity(0.001)
            .frame(width: 0, height: 0)
            .allowsHitTesting(false)
            .accessibilityHidden(true)
        }
    }

    private func resolvedDirection(for translation: CGSize, hasUp: Bool) -> DeckSwipeDirection? {
        if hasUp, translation.height < -upThreshold, abs(translation.height) > abs(translation.width) * 1.15 {
            return .up
        }
        if translation.width > swipeThreshold {
            return .right
        }
        if translation.width < -swipeThreshold {
            return .left
        }
        return nil
    }

    private func commitSwipe(_ direction: DeckSwipeDirection, ctrl: DeckController) {
        guard !isAnimatingOut, ctrl.currentItem != nil else { return }
        if direction == .up, ctrl.detail?.labels.up == nil { return }

        #if !targetEnvironment(macCatalyst)
        UIImpactFeedbackGenerator(style: .light).impactOccurred()
        #endif

        isAnimatingOut = true
        if reduceMotion {
            withAnimation(.easeInOut(duration: 0.14)) {
                ctrl.commit(direction)
                dragOffset = .zero
                isAnimatingOut = false
            }
        } else {
            let flyOut: CGSize = switch direction {
            case .right: CGSize(width: 480, height: 24)
            case .left: CGSize(width: -480, height: 24)
            case .up: CGSize(width: 0, height: -520)
            }
            withAnimation(.easeOut(duration: 0.18)) {
                dragOffset = flyOut
            }
            Task { @MainActor in
                try? await Task.sleep(for: .milliseconds(160))
                ctrl.commit(direction)
                dragOffset = .zero
                isAnimatingOut = false
            }
        }
    }

    /// After each swipe: what it was and a big Undo, for four seconds.
    private func undoBar(_ ctrl: DeckController, label: String, serial: Int) -> some View {
        HStack(spacing: Theme.Spacing.md) {
            Text(label.prefix(1).uppercased() + label.dropFirst())
                .font(.body.weight(.semibold))
                .foregroundStyle(Theme.textPrimary)
            Spacer(minLength: 8)
            Button {
                performUndo(ctrl)
            } label: {
                Label("Undo", systemImage: "arrow.uturn.backward")
                    .font(.body.weight(.semibold))
                    .padding(.horizontal, 18).padding(.vertical, 10)
                    .background(Theme.textPrimary, in: Capsule())
                    .foregroundStyle(Theme.canvas)
            }
            .buttonStyle(.plain)
            .accessibilityLabel("Undo \(label)")
        }
        .padding(.leading, 20).padding(.trailing, 8).padding(.vertical, 8)
        .background(.regularMaterial, in: Capsule())
        .overlay(Capsule().strokeBorder(Theme.hairline, lineWidth: 1))
        .shadow(color: .black.opacity(0.12), radius: 10, y: 4)
        .padding(.horizontal, Theme.Spacing.lg)
        .padding(.bottom, 92)
        .frame(maxWidth: 520)
        .transition(.move(edge: .bottom).combined(with: .opacity))
        .id(serial)
        .task(id: serial) {
            try? await Task.sleep(for: .seconds(4))
            withAnimation(.easeOut(duration: 0.2)) { ctrl.clearLastSwipe(serial) }
        }
    }

    private func performUndo(_ ctrl: DeckController) {
        guard ctrl.canUndo, !isAnimatingOut else { return }
        #if !targetEnvironment(macCatalyst)
        UIImpactFeedbackGenerator(style: .light).impactOccurred()
        #endif
        withAnimation(reduceMotion ? .easeInOut(duration: 0.14) : Theme.Motion.snappy) {
            dragOffset = .zero
            ctrl.undo()
        }
    }
}

// MARK: - Card Face

struct DeckCardFace: View {
    let item: DeckItem
    let image: UIImage?
    let showingContext: Bool
    let labels: DeckLabels
    let dragOffset: CGSize
    let threshold: CGFloat
    let upThreshold: CGFloat
    let onToggleContext: () -> Void

    private var activeTint: (color: Color, label: String, strength: Double)? {
        if let up = labels.up,
           dragOffset.height < -24,
           abs(dragOffset.height) > abs(dragOffset.width) * 1.15 {
            let s = min(1.0, Double(-dragOffset.height) / Double(upThreshold))
            return (Color.gray, up, s)
        }
        if dragOffset.width > 20 {
            let s = min(1.0, Double(dragOffset.width) / Double(threshold))
            return (Theme.live, labels.right, s)
        }
        if dragOffset.width < -20 {
            let s = min(1.0, Double(-dragOffset.width) / Double(threshold))
            return (Theme.error, labels.left, s)
        }
        return nil
    }

    var body: some View {
        VStack(spacing: Theme.Spacing.sm) {
            ZStack {
                Color.black

                if let image {
                    Image(uiImage: image)
                        .resizable()
                        .interpolation(.none)
                        .aspectRatio(1, contentMode: .fit)
                        .frame(maxWidth: .infinity, maxHeight: .infinity)
                } else {
                    VStack(spacing: 6) {
                        Image(systemName: "photo")
                            .font(.title2)
                            .foregroundStyle(.secondary)
                        Text("Image unavailable")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    }
                }

                // Swipe direction tint + stamp badge.
                if let tint = activeTint {
                    tint.color
                        .opacity(0.26 * tint.strength)
                        .allowsHitTesting(false)

                    Text(tint.label.uppercased())
                        .font(.title2.weight(.heavy))
                        .tracking(1.2)
                        .foregroundStyle(.white)
                        .padding(.horizontal, 16)
                        .padding(.vertical, 8)
                        .background(tint.color.opacity(0.92), in: RoundedRectangle(cornerRadius: 10, style: .continuous))
                        .overlay(
                            RoundedRectangle(cornerRadius: 10, style: .continuous)
                                .strokeBorder(.white.opacity(0.85), lineWidth: 2)
                        )
                        .opacity(min(1.0, tint.strength * 1.15))
                        .allowsHitTesting(false)
                }

                // Context toggle pill in top-right corner when available.
                if item.hasContext {
                    VStack {
                        HStack {
                            Spacer()
                            Button {
                                onToggleContext()
                            } label: {
                                Label(
                                    showingContext ? "Crop" : "Context",
                                    systemImage: showingContext ? "viewfinder" : "square.dashed"
                                )
                                .font(.caption.weight(.semibold))
                                .foregroundStyle(.white)
                                .padding(.horizontal, 10)
                                .padding(.vertical, 6)
                                .background(.black.opacity(0.65), in: Capsule())
                            }
                            .buttonStyle(.plain)
                            .accessibilityLabel(showingContext ? "Show crop image" : "Show context image")
                        }
                        Spacer()
                    }
                    .padding(10)
                }
            }
            .aspectRatio(1, contentMode: .fit)
            .clipShape(RoundedRectangle(cornerRadius: 10, style: .continuous))
            .contentShape(Rectangle())
            .onTapGesture {
                if item.hasContext {
                    onToggleContext()
                }
            }

            HStack(spacing: 6) {
                if let caption = item.displayCaption {
                    Text(caption)
                        .font(.footnote.weight(.medium))
                        .foregroundStyle(Theme.textSecondary)
                        .lineLimit(2)
                        .multilineTextAlignment(.center)
                } else {
                    Text(item.id)
                        .font(.system(.footnote, design: .monospaced))
                        .foregroundStyle(Theme.textSecondary)
                }

                if showingContext {
                    Text("· Context")
                        .font(.caption.weight(.semibold))
                        .foregroundStyle(Theme.accent)
                }
            }
            .frame(maxWidth: .infinity)
            .padding(.bottom, 2)
        }
        .padding(Theme.Spacing.md)
        .styrmanCard()
        .overlay(
            RoundedRectangle(cornerRadius: Theme.Radius.card, style: .continuous)
                .strokeBorder(
                    activeTint.map { $0.color.opacity(0.75 * $0.strength) } ?? .clear,
                    lineWidth: 2
                )
        )
    }
}

// MARK: - Action Button

private struct DeckActionButton: View {
    let title: String
    let symbol: String
    let tint: Color
    let disabled: Bool
    let action: () -> Void
    @Environment(\.colorScheme) private var scheme

    var body: some View {
        Button(action: action) {
            HStack(spacing: 6) {
                Image(systemName: symbol)
                    .font(.subheadline.weight(.bold))
                Text(title)
                    .font(.subheadline.weight(.semibold))
                    .lineLimit(1)
            }
            .foregroundStyle(tint)
            .frame(maxWidth: .infinity, minHeight: 48)
            .padding(.horizontal, 12)
            .background(tint.opacity(scheme == .dark ? 0.18 : 0.11), in: RoundedRectangle(cornerRadius: 12, style: .continuous))
            .overlay(
                RoundedRectangle(cornerRadius: 12, style: .continuous)
                    .strokeBorder(tint.opacity(0.35), lineWidth: 1)
            )
        }
        .buttonStyle(.plain)
        .disabled(disabled)
        .accessibilityLabel(title)
    }
}

// MARK: - Inbox & Session List Summary Row

/// Several open decks, folded into one row: "3 decks · 84 cards to go".
struct DeckGroupHeader: View {
    let count: Int
    let remaining: Int
    let expanded: Bool
    let toggle: () -> Void

    var body: some View {
        Button(action: toggle) {
            HStack(spacing: Theme.Spacing.md) {
                Image(systemName: "square.stack.3d.up.fill")
                    .font(.title3)
                    .foregroundStyle(Theme.accent)
                    .frame(width: 34, height: 34)
                    .background(Theme.accent.opacity(0.12), in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                Text("\(count) decks · \(remaining) \(remaining == 1 ? "card" : "cards") to go")
                    .font(.subheadline.weight(.semibold))
                    .foregroundStyle(Theme.textPrimary)
                Spacer(minLength: 4)
                Image(systemName: "chevron.right")
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(.tertiary)
                    .rotationEffect(.degrees(expanded ? 90 : 0))
            }
            .padding(Theme.Spacing.md)
            .frame(maxWidth: .infinity, alignment: .leading)
            .styrmanCard(accentBar: Theme.accent)
        }
        .buttonStyle(.plain)
        .accessibilityLabel("\(count) decks, \(remaining) cards to go")
        .accessibilityHint(expanded ? "Collapses the decks" : "Shows the decks")
    }
}

struct DeckSummaryRow: View {
    let deck: DeckSummary
    let machine: String?
    let connection: DaemonConnection
    var isHidden = false
    var visibilityAction: (() -> Void)? = nil
    var inboxCard = false
    let open: () -> Void

    @State private var sharing = DeckSharing()

    var body: some View {
        Button(action: open) {
            HStack(spacing: Theme.Spacing.md) {
                Image(systemName: "square.stack.3d.up.fill")
                    .font(.title3)
                    .foregroundStyle(Theme.accent)
                    .frame(width: 34, height: 34)
                    .background(Theme.accent.opacity(0.12), in: RoundedRectangle(cornerRadius: 8, style: .continuous))

                VStack(alignment: .leading, spacing: 3) {
                    if !inboxCard || !Theme.selected.isCode {
                        Text(deck.summaryLine)
                            .font(.subheadline.weight(.semibold))
                            .foregroundStyle(Theme.textPrimary)
                            .lineLimit(2)
                            .multilineTextAlignment(.leading)
                    }

                    if let machine, !machine.isEmpty {
                        Text(machine)
                            .font(.caption)
                            .foregroundStyle(Theme.textSecondary)
                            .lineLimit(1)
                    } else if deck.total > 0 {
                        ProgressView(value: Double(deck.answered), total: Double(deck.total))
                            .tint(Theme.accent)
                            .frame(maxWidth: 160)
                    }
                }

                Spacer(minLength: 4)

                Image(systemName: "chevron.right")
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(.tertiary)
            }
            .padding(Theme.Spacing.md)
            .frame(maxWidth: .infinity, alignment: .leading)
            .styrmanCard(accentBar: Theme.accent, codeTitle: inboxCard ? deck.summaryLine : nil)
        }
        .buttonStyle(.plain)
        .accessibilityLabel("Card deck: \(deck.summaryLine)")
        .contextMenu {
            Button("Share link…", systemImage: "square.and.arrow.up") {
                Task { await sharing.share(deck.id, title: deck.title, on: connection) }
            }
            .disabled(sharing.busy)
            Button("Stop sharing", role: .destructive) {
                sharing.confirmStop = true
            }
            .disabled(sharing.busy)
            if let visibilityAction {
                if isHidden {
                    Button("Show again", systemImage: "eye") {
                        visibilityAction()
                    }
                } else {
                    Button("Hide", systemImage: "eye.slash") {
                        visibilityAction()
                    }
                }
            }
        }
        .modifier(DeckSharingPresentation(sharing: sharing, deckId: deck.id, connection: connection))
    }
}

@MainActor
@Observable
final class DeckSharing {
    struct Link: Identifiable {
        let id = UUID()
        let title: String
        let response: DeckShareResponse
    }

    var link: Link?
    var confirmStop = false
    var showError = false
    private(set) var errorMessage = ""
    private(set) var busy = false

    func share(_ id: String, title: String, on connection: DaemonConnection) async {
        guard !busy else { return }
        busy = true
        defer { busy = false }
        do {
            let response = try await connection.shareDeck(id)
            link = Link(title: title, response: response)
        } catch {
            report(error)
        }
    }

    func unshare(_ id: String, on connection: DaemonConnection) async {
        guard !busy else { return }
        busy = true
        defer { busy = false }
        do {
            let response = try await connection.unshareDeck(id)
            if !response.revoked {
                errorMessage = "Couldn't stop sharing this deck."
                showError = true
            }
        } catch {
            report(error)
        }
    }

    private func report(_ error: Error) {
        errorMessage = error.localizedDescription
        showError = true
    }
}

struct DeckSharingPresentation: ViewModifier {
    @Environment(\.textSizing) private var textSizing
    @Bindable var sharing: DeckSharing
    let deckId: String
    let connection: DaemonConnection

    func body(content: Content) -> some View {
        content
            .sheet(item: $sharing.link) { link in
                DeckShareSheet(deckId: deckId, connection: connection, link: link)
                    .carryingTextSize(textSizing)
            }
            .alert("Stop sharing?", isPresented: $sharing.confirmStop) {
                Button("Cancel", role: .cancel) {}
                Button("Stop sharing", role: .destructive) {
                    Task { await sharing.unshare(deckId, on: connection) }
                }
            } message: {
                Text("Links to this deck will stop working.")
            }
            .alert("Deck sharing", isPresented: $sharing.showError) {
                Button("OK", role: .cancel) {}
            } message: {
                Text(sharing.errorMessage)
            }
    }
}

private struct DeckShareSheet: View {
    @Environment(\.openURL) private var openURL
    @Environment(\.dismiss) private var dismiss

    let deckId: String
    let connection: DaemonConnection
    let link: DeckSharing.Link

    @State private var updatedLink: DeckShareResponse?
    @State private var shareAnyway = false
    @State private var enabling = false
    @State private var approvalURL: URL?
    @State private var errorMessage = ""
    @State private var showError = false

    private var response: DeckShareResponse { updatedLink ?? link.response }

    var body: some View {
        Group {
            if response.funnel == .off && !shareAnyway {
                VStack(spacing: Theme.Spacing.md) {
                    Text("Internet access is off, so the link only works on this Mac. Turn it on?")
                    Button(approvalURL == nil ? "Turn on" : "Retry") {
                        Task { await enableFunnel() }
                    }
                    .buttonStyle(.borderedProminent)
                    if let approvalURL {
                        Button("Open Tailscale") { openURL(approvalURL) }
                    }
                    Button("Share anyway") { shareAnyway = true }
                    Button("Cancel", role: .cancel) { dismiss() }
                    if enabling { ProgressView() }
                }
                .padding()
                .disabled(enabling)
            } else {
                VStack(spacing: 0) {
                    if response.funnel == .unknown {
                        Text("This Mac may need Tailscale Funnel.")
                            .font(.footnote)
                            .foregroundStyle(.secondary)
                            .padding()
                    }
                    DeckActivitySheet(url: response.url, title: link.title)
                }
            }
        }
        .interactiveDismissDisabled(enabling)
        .alert("Deck sharing", isPresented: $showError) {
            if let approvalURL {
                Button("Open Tailscale") { openURL(approvalURL) }
            }
            Button("OK", role: .cancel) {}
        } message: {
            Text(errorMessage)
        }
    }

    private func enableFunnel() async {
        guard !enabling else { return }
        enabling = true
        approvalURL = nil
        defer { enabling = false }
        do {
            _ = try await connection.enableDeckFunnel()
            // The first link may be a loopback URL. Get the link with Funnel enabled.
            updatedLink = try await connection.shareDeck(deckId)
        } catch {
            approvalURL = (error as? DeckFunnelApproval)?.url
            errorMessage = error.localizedDescription
            showError = true
        }
    }
}

/// One share item, so Copy copies the link (with a separate text item it copied
/// only the text). Messages, mail and the rest get the text with the link.
final class DeckLinkItem: NSObject, UIActivityItemSource {
    let url: URL
    let title: String

    init(url: URL, title: String) {
        self.url = url
        self.title = title
    }

    func activityViewControllerPlaceholderItem(_ controller: UIActivityViewController) -> Any { url }

    func activityViewController(_ controller: UIActivityViewController,
                                itemForActivityType type: UIActivity.ActivityType?) -> Any? {
        Self.item(for: type, url: url, title: title)
    }

    func activityViewController(_ controller: UIActivityViewController,
                                subjectForActivityType type: UIActivity.ActivityType?) -> String {
        "Label this deck: \(title)"
    }

    static func item(for type: UIActivity.ActivityType?, url: URL, title: String) -> Any {
        if type == .copyToPasteboard || type == .addToReadingList || type == .openInIBooks {
            return url
        }
        return "Label this deck: \(title)\n\(url.absoluteString)"
    }
}

private struct DeckActivitySheet: UIViewControllerRepresentable {
    @Environment(\.dismiss) private var dismiss

    let url: URL
    let title: String

    func makeUIViewController(context: Context) -> UIActivityViewController {
        let controller = UIActivityViewController(
            activityItems: [DeckLinkItem(url: url, title: title)],
            applicationActivities: nil
        )
        controller.completionWithItemsHandler = { [dismiss] _, _, _, _ in
            dismiss()
        }
        return controller
    }

    func updateUIViewController(_ controller: UIActivityViewController, context: Context) {}
}

#if !targetEnvironment(macCatalyst)
extension Notification.Name {
    static let styrmanDeviceShaken = Notification.Name("styrmanDeviceShaken")
}

extension UIWindow {
    /// Shake to undo in a card deck (the system's own shake-to-undo needs an undo
    /// manager on a text view; the deck has none).
    open override func motionEnded(_ motion: UIEvent.EventSubtype, with event: UIEvent?) {
        if motion == .motionShake {
            NotificationCenter.default.post(name: .styrmanDeviceShaken, object: nil)
        }
        super.motionEnded(motion, with: event)
    }
}
#endif
