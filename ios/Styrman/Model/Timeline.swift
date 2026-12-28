// Folds a session's event stream into display items. Tool calls update in place by
// call id, permission cards close when resolved, streamed text merges by message id.

import Foundation
import Observation

struct ToolItem: Hashable, Sendable {
    var call: String
    var tool: ToolInfo
    var status: ToolStatus
    var output: ToolOutput?
}

/// A shell command or agent the agent left running in the background, from its
/// start until Claude Code says it's done.
struct AgentTask: Identifiable, Hashable, Sendable {
    let id: String          // the tool call
    var tool: ToolInfo
    let started: Date
    /// When and how it ended: "completed", "failed", "killed", …
    var ended: (at: Date, status: String, summary: String?)?
    /// Styrman saw the shell start (`task_started`): a Bash task is only counted
    /// as running once confirmed, when its session has confirmed shells at all.
    var confirmed = false

    /// How long a task with no end on record counts as running.
    static let staleAfter: TimeInterval = 12 * 3600
    /// The summary of the end styrd writes when a `TaskStop` ends a task; a real
    /// `task_ended` that comes later replaces it.
    static let stoppedSummary = "Stopped with TaskStop"
    var stopped: Bool { ended?.summary == Self.stoppedSummary }

    var isAgent: Bool { tool.name != "Bash" }

    /// No end on record, and started long enough ago that it has surely ended.
    func isStale(at now: Date) -> Bool {
        ended == nil && now.timeIntervalSince(started) > Self.staleAfter
    }
    var title: String {
        tool.input["description"]?.string ?? tool.input["command"]?.string ?? tool.title
    }

    static func == (a: Self, b: Self) -> Bool {
        a.id == b.id && a.tool == b.tool && a.started == b.started && a.confirmed == b.confirmed
            && a.ended?.at == b.ended?.at && a.ended?.status == b.ended?.status
    }
    func hash(into h: inout Hasher) { h.combine(id) }
}

struct PermissionItem: Hashable, Sendable {
    var request: String
    var tool: ToolInfo
    var reason: String?
    var options: [PermissionOption]
    var expiresAt: Date?
    var requestedAt: Date? = nil
    var resolution: (outcome: PermissionOutcome, by: Resolver)?
    var decision: PermissionDecision? = nil
    var commandComparison: CommandComparison? = nil

    static func == (a: Self, b: Self) -> Bool {
        a.request == b.request && a.isOpen == b.isOpen && a.decision == b.decision
            && a.commandComparison == b.commandComparison
    }
    func hash(into h: inout Hasher) { h.combine(request) }

    var isOpen: Bool { resolution == nil }
    var isDenied: Bool {
        guard case .selected(_, let kind) = resolution?.outcome else { return false }
        return kind == .rejectOnce || kind == .rejectAlways
    }

    var resolutionText: String? {
        guard let (outcome, by) = resolution else { return nil }
        let who: String = switch by {
        case .phone: "on the phone"
        case .terminal: "in the terminal"
        case .otherClient: "elsewhere"
        case .daemon: "by Styrman"
        }
        switch outcome {
        case .selected(_, let kind): return (kind.isAllow ? "Allowed " : kind == .other ? "Answered " : "Denied ") + who
        case .sentUnconfirmed: return "Answer sent · Unconfirmed"
        case .timedOut: return "Not answered from the phone in time"
        case .cancelled: return by == .daemon ? "Request closed" : "Answered " + who
        }
    }
}

enum TimelineItem: Identifiable, Hashable, Sendable {
    case divider(id: String, text: String, at: Date)
    case user(id: String, text: String, fromPhone: Bool, at: Date, readAt: Date? = nil)
    case assistant(id: String, text: String, at: Date)
    case reasoning(id: String, notes: [String])
    case tool(id: String, ToolItem)
    case permission(id: String, PermissionItem)
    case plan(id: String, [PlanEntry])
    case notice(id: String, text: String, warning: Bool, at: Date = .distantPast)
    case file(id: String, SharedFile)
    /// The project's checks after the turn; updated in place as the run ends.
    case checks(id: String, ChecksBrief)
    /// The Lead's report of a finished goal, as one card.
    case goalReport(id: String, GoalReportItem)

    var id: String {
        switch self {
        case .divider(let id, _, _), .user(let id, _, _, _, _), .assistant(let id, _, _), .tool(let id, _),
             .permission(let id, _), .plan(let id, _), .notice(let id, _, _, _), .file(let id, _),
             .checks(let id, _), .reasoning(let id, _), .goalReport(let id, _): id
        }
    }
}

/// Presentation of the Lead's startup instructions and any separately authored prompt.
struct LeadPlaybookPresentation {
    private static let heading = "# Styrman Lead playbook"
    private static let backgroundStart = "[Styrman background — not a user message]\n"
    private static let backgroundEnd = "\n[End Styrman background]\n\n"

    let playbook: TimelineItem
    let continuation: TimelineItem?

    static func isPlaybook(_ text: String, role: String?) -> Bool {
        role == "lead" && text.hasPrefix(heading)
    }

    init?(item: TimelineItem, role: String?) {
        guard role == "lead" else { return nil }

        switch item {
        case .user(let id, let text, let fromPhone, let at, let readAt):
            if Self.isPlaybook(text, role: role) {
                playbook = item
                continuation = nil
            } else if text.hasPrefix(Self.backgroundStart + Self.heading),
                      let end = text.range(of: Self.backgroundEnd) {
                let remainder = String(text[end.upperBound...])
                playbook = .user(id: id, text: String(text[..<end.lowerBound]) + "\n[End Styrman background]",
                                 fromPhone: fromPhone, at: at, readAt: remainder.isEmpty ? readAt : nil)
                continuation = remainder.isEmpty ? nil : .user(id: id, text: remainder, fromPhone: fromPhone,
                                                                 at: at, readAt: readAt)
            } else {
                return nil
            }
        case .notice(_, let text, false, _) where text.hasPrefix("Styrman background:\n" + Self.heading):
            // The daemon can already have separated the context from the owner's prompt.
            playbook = item
            continuation = nil
        default:
            return nil
        }
    }
}

@MainActor
@Observable
final class SessionTimeline {
    let sessionId: String
    /// The items, read without observing them. The conversation follows
    /// `historyRefresh` instead, which a big session bumps at most 4 times a second:
    /// observing the items redrew the whole conversation for every event.
    @ObservationIgnored private var storedItems: [TimelineItem] = []
    var items: [TimelineItem] {
        _ = itemsRevision
        return storedItems
    }

    private func replaceItems(_ items: [TimelineItem], refreshHistory: Bool) {
        storedItems = items
        if refreshHistory { historyItemsRevision &+= 1 }
        itemsRevision &+= 1
        if refreshHistory { historyChanged() }
    }
    private var itemsRevision = 0
    @ObservationIgnored private var historyItemsRevision = 0
    /// Bumped when an approval or question comes or goes: views showing the open
    /// ones (the waiting bar, the session list) follow this, not every event.
    private var permissionsRevision = 0
    /// Bumped when an agent reply arrives or grows.
    private var repliesRevision = 0
    /// Reply actions and speech triggers only care when the message identity changes.
    private(set) var latestReplyID: String?
    @ObservationIgnored private var followUpTurns = FollowUpTurns()
    // Preparation and readiness only observe turn boundaries, not streamed text.
    private var followUpTurnRevision = 0
    var activeFollowUpTurn: UInt64? {
        _ = followUpTurnRevision
        return isLive ? followUpTurns.activeStart : nil
    }

    func followUpCompletion(for draft: FollowUpDraft, summary: SessionSummary?) -> FollowUpDraft.Completion? {
        if let ready = draft.ready { return ready }
        if let historyBefore, draft.turnStart < historyBefore { return nil }
        _ = followUpTurnRevision
        if let completion = followUpTurns.completion(for: draft, caughtUpStatus: nil) {
            return completion
        }
        guard let summary, summary.status == .waiting || summary.status == .done || summary.status == .error,
              isLive, lastSeq == summary.lastSeq else { return nil }
        return followUpTurns.completion(for: draft, caughtUpStatus: summary.status)
    }
    private(set) var lastSeq: UInt64 = 0
    /// Some live events never arrived and asking again didn't bring them.
    private(set) var historyIncomplete = false
    /// The subscription completed, so `lastSeq` is a real position, zero included.
    @ObservationIgnored var cursorKnown = false

    /// A card the Mac says is open but whose event was never applied: add it
    /// without reloading what's on screen.
    func restoreCard(_ event: Event) {
        guard case .permissionRequested(let request, _, _, _, _, _, _) = event.kind,
              !hasPermission(request), event.seq <= lastSeq else { return }
        var newItems = items
        var newPending = storedPending
        var newStatus = status
        guard apply(event, items: &newItems, promotePreview: false, status: &newStatus,
                    pending: &newPending, reconcilePending: false) else { return }
        if historyBefore != nil {
            windowEvents.insert(event, at: windowEvents.firstIndex { $0.seq > event.seq } ?? windowEvents.count)
        }
        cardsChanged(to: newItems)
    }

    /// After a gap: an open card the Mac no longer lists was closed by an event
    /// that never arrived.
    func retireCards(notIn open: Set<String>) {
        var newItems = items
        var changed = false
        for (request, i) in permissionIndex where !open.contains(request) {
            guard i < newItems.count, case .permission(let id, var card) = newItems[i], card.isOpen else { continue }
            card.resolution = (.cancelled, .daemon)
            newItems[i] = .permission(id: id, card)
            changed = true
        }
        if changed { cardsChanged(to: newItems) }
    }

    private func cardsChanged(to newItems: [TimelineItem]) {
        storedItems = newItems
        historyItemsRevision &+= 1
        itemsRevision &+= 1
        historyChanged()
        permissionsRevision &+= 1
    }
    /// Stop waiting for what the Mac couldn't send again, so it isn't asked for twice.
    func acceptGap(through: UInt64) {
        lastSeq = max(lastSeq, through)
        historyIncomplete = true
    }
    /// Oldest contiguous window position. An earlier open permission may also
    /// be present. Keep the source events only while the older history is missing.
    private(set) var historyBefore: UInt64?
    var loadingEarlier = false
    @ObservationIgnored private var windowEvents: [Event] = []
    @ObservationIgnored private var olderPromptReplay: (before: UInt64, prompts: Set<UUID>)?
    private var restoredOffline = false
    @MainActor @Observable
    final class LiveReply {
        let id = "live-\(UUID())"
        var text: String

        init(_ text: String) { self.text = text }
    }

    /// The cached projection keeps its own reference until the recorded row
    /// replaces it. Growth only invalidates the reply view reading its text.
    @ObservationIgnored private var liveReply: LiveReply?
    @ObservationIgnored private var liveReplyIndex = 0
    var preview: String? { liveReply?.text }

    /// Previews of interrupted (or never recorded) replies, kept as rows: they are
    /// the only copy until the record arrives. `after` is the row above.
    private struct KeptPreview {
        let id: String
        let text: String
        let row: TimelineItem
        let after: String?
    }
    @ObservationIgnored private var keptPreviews: [KeptPreview] = []
    /// A reply that isn't the preview's text was recorded since it last changed.
    @ObservationIgnored private var repliedSincePreview = false
    /// The last message of the turn that just ended.
    @ObservationIgnored private var endedWith: String?

    /// History caught up and live events flowing.
    var isLive = false {
        didSet {
            if isLive {
                if restoredOffline { restoredOffline = false }
                if !loaded { loaded = true }
                if !oldValue, reasoningIndex == nil, !turnEnded { projectionChanged() }
            } else {
                shrinkTask?.cancel()
                cancelPreviewDrop()
                if status != nil { status = nil }
            }
        }
    }

    /// When the Mac began recording when background tasks end (`task_ended`): tasks
    /// started earlier have no ending on record and would look running forever.
    nonisolated static let tasksRecordedSince = Date(timeIntervalSince1970: 1795816657)

    /// Shell commands and agents left running in the background, oldest first.
    private(set) var tasks: [AgentTask] = []
    /// Running now. A task with no end on record that started over `AgentTask.staleAfter`
    /// ago has ended without a `task_ended` (stopped, or cut off across a compaction).
    var runningTasks: [AgentTask] { running(at: .now) }

    /// Shells count once their start is confirmed. Sessions recorded before starts were
    /// (no confirmed shell at all) keep counting their completed background calls.
    func running(at now: Date) -> [AgentTask] {
        let confirmedShells = tasks.contains { $0.confirmed }
        return tasks.filter {
            $0.ended == nil && !$0.isStale(at: now) && ($0.isAgent || $0.confirmed || !confirmedShells)
        }
    }

    /// When a task with no end goes stale, after `now`: the footer and sheet refresh then.
    func staleDates(after now: Date) -> [Date] {
        tasks.compactMap { $0.ended == nil ? $0.started.addingTimeInterval(AgentTask.staleAfter) : nil }
            .filter { $0 > now }
    }

    private func trackTask(_ e: Event, into tasks: inout [AgentTask]) -> Bool {
        switch e.kind {
        case .toolCall(let call, let tool, let status, _)
            where tool.input["run_in_background"]?.bool == true && !call.isEmpty && e.at >= Self.tasksRecordedSince
                // Pending calls may still be waiting for permission, and never started.
                && (status == .completed || status == .failed):
            if let i = tasks.firstIndex(where: { $0.id == call }) {
                tasks[i].tool = tool
                if status == .failed, tasks[i].ended == nil { tasks[i].ended = (e.at, "failed", nil) }
            } else {
                tasks.append(AgentTask(id: call, tool: tool, started: e.at,
                                            ended: status == .failed ? (e.at, "failed", nil) : nil))
            }
            return true
        case .taskStarted(let call, _):
            if let i = tasks.firstIndex(where: { $0.id == call }), !tasks[i].confirmed {
                tasks[i].confirmed = true
                return true
            }
            return false
        case .taskEnded(let call, let status, let summary):
            // The first real end counts; one styrd wrote for a stop gives way to it.
            if let i = tasks.firstIndex(where: { $0.id == call }), tasks[i].ended == nil || tasks[i].stopped {
                tasks[i].ended = (e.at, status, summary)
                return true
            }
            return false
        case .sessionEnded, .sessionStarted(_, _, "new"), .sessionStarted(_, _, "resume"):
            // Claude Code's background tasks don't outlive it (they do outlive a
            // compaction or /clear, which start anew in the same process).
            var changed = false
            for i in tasks.indices where tasks[i].ended == nil {
                tasks[i].ended = (e.at, "ended", nil)
                changed = true
            }
            return changed
        default:
            return false
        }
    }

    /// The agent's status line while it works ("Crunching… (3s · thinking)"), and
    /// when it was read (its clock runs on from there).
    private(set) var status: WorkStatus?
    private(set) var statusAt = Date()

    /// Since when it's been thinking (for "still thinking…").
    private(set) var thinkingSince: Date?

    /// The latest step, reasoning and to-dos, for the status line. Its own observable:
    /// only the views that read it redraw, not the conversation.
    @ObservationIgnored let activity = WorkActivity()

    func showStatus(_ s: WorkStatus?) {
        guard s != status else { return }
        if s?.thinking == true { if status?.thinking != true { thinkingSince = .now } } else { thinkingSince = nil }
        status = s
        statusAt = .now
    }

    /// A shorter preview waiting to be shown (see `showPreview`).
    @ObservationIgnored private var shrinkTask: Task<Void, Never>?

    /// A preview the Mac has withdrawn, waiting to be dropped (see `showPreview`).
    @ObservationIgnored private var dropTask: Task<Void, Never>?

    func showPreview(_ text: String?) {
        guard !turnEnded else { return }
        guard let text, !text.isEmpty else {
            shrinkTask?.cancel()
            // The text before a step often arrives just after the terminal stops
            // showing it: wait that long, so it can still turn into the message.
            // Status updates repeat the empty preview; they don't restart the wait.
            guard liveReply != nil, dropTask == nil else { return }
            dropTask = Task { [weak self] in
                try? await Task.sleep(for: Self.toolHold)
                guard !Task.isCancelled, let self else { return }
                self.forgetPreview()
                self.projectionChanged()
            }
            return
        }
        shrinkTask?.cancel()
        cancelPreviewDrop()
        acceptPreview(text, debounce: true)
    }

    private func cancelPreviewDrop() {
        dropTask?.cancel()
        dropTask = nil
    }

    private func forgetPreview() {
        shrinkTask?.cancel()
        cancelPreviewDrop()
        liveReply = nil
        lastPreview = nil
    }

    private func acceptPreview(_ text: String, debounce: Bool) {
        let visible: String?
        if let lastPreview, lastPreview.raw == text, lastPreview.revision == itemsRevision {
            visible = lastPreview.visible
        } else {
            var recent: [String: (raw: String, normalized: String)] = [:]
            let start = min(turnStartIndex, storedItems.count)
            for case .assistant(let id, let raw, _) in storedItems[start...].suffix(12) {
                if let cached = recentReplies[id], cached.raw == raw {
                    recent[id] = cached
                } else {
                    recent[id] = (raw, Self.words(raw))
                }
            }
            recentReplies = recent
            visible = Self.unsaid(Self.withoutUpdateNotice(text), replies: recent.values.map(\.normalized))
            lastPreview = (text, itemsRevision, visible)
        }
        guard let visible, visible != preview else { return }
        if let current = liveReply {
            if Self.covers(visible, in: current.text) { return }
            if Self.covers(current.text, in: visible) {
                current.text = visible
                repliedSincePreview = false
                return
            }
            if debounce, visible.count < current.text.count {
                // Debounce a shorter replacement while the terminal redraws.
                shrinkTask = Task { [weak self] in
                    try? await Task.sleep(for: .seconds(1))
                    guard !Task.isCancelled else { return }
                    self?.acceptPreview(text, debounce: false)
                }
                return
            }
        }
        startPreview(visible)
    }

    private func startPreview(_ text: String) {
        liveReply = LiveReply(text)
        repliedSincePreview = false
        liveReplyIndex = storedItems.count
        while liveReplyIndex > turnStartIndex, case .tool(let id, _) = storedItems[liveReplyIndex - 1],
              holdUntil[id] != nil {
            liveReplyIndex -= 1
        }
        projectionChanged()
    }

    /// Only the notice as Claude draws it (mark and action), on its own line or
    /// after reply text, so a reply that mentions an update keeps its words.
    private nonisolated static func withoutUpdateNotice(_ text: String) -> String {
        text.replacingOccurrences(
            of: #"(?m)\s*[✓✔✗✘] *(Update installed *· */?[Rr]estart to (apply|update)|Auto-update failed *· *(Run|Try) `?claude doctor[^\n]*)[ \t]*$"#,
            with: "", options: .regularExpression)
            .trimmingCharacters(in: .whitespacesAndNewlines)
    }

    private nonisolated static func words(_ text: String) -> String {
        text.filter { !"*`#>".contains($0) }.split(whereSeparator: \.isWhitespace).joined(separator: " ")
    }

    private nonisolated static func previewWords(_ text: String) -> String {
        words(text.hasPrefix("…") ? String(text.dropFirst()) : text)
    }

    /// A preview may end in an unfinished word. Match its full normalized text
    /// at a word boundary. When the start has scrolled off, the sample can also
    /// start inside the reply and still end mid-word.
    private nonisolated static func covers(_ preview: String, in reply: String) -> Bool {
        let body = previewWords(preview)
        guard !body.isEmpty else { return false }
        // The text being compared can itself be the previous terminal sample.
        let reply = " " + previewWords(reply)
        let sample = " " + body
        if body.contains(" ") {
            if preview.hasPrefix("…") { return reply.contains(sample) }
            if reply.hasPrefix(sample) { return true }
        }
        return (reply + " ").contains(sample + " ")
    }

    /// Compare the words, since the terminal and transcript mark up replies differently.
    nonisolated static func alreadySaid(_ preview: String, in items: some Collection<TimelineItem>) -> Bool {
        alreadySaid(preview, replies: items.compactMap {
            if case .assistant(_, let text, _) = $0 { return words(text) }
            return nil
        })
    }

    private nonisolated static func alreadySaid(_ preview: String, replies: [String]) -> Bool {
        let body = previewWords(preview)
        return !body.isEmpty && replies.contains { (" " + $0).contains(" " + body) }
    }

    @ObservationIgnored private var recentReplies: [String: (raw: String, normalized: String)] = [:]
    @ObservationIgnored private var lastPreview: (raw: String, revision: Int, visible: String?)?

    /// Drop leading paragraphs already in the transcript and a trailing status line.
    private nonisolated static func unsaid(_ text: String, replies: [String]) -> String? {
        var paragraphs = text.components(separatedBy: "\n\n")[...]
        while let first = paragraphs.first, first.trimmingCharacters(in: .whitespaces).isEmpty || alreadySaid(first, replies: replies) {
            paragraphs.removeFirst()
        }
        if let last = paragraphs.last, last.range(of: #"^[^\n]{1,120} · (\d+[hms] ?)+…?$"#, options: .regularExpression) != nil {
            paragraphs.removeLast()
        }
        let rest = paragraphs.joined(separator: "\n\n")
        return rest.isEmpty ? nil : rest
    }
    /// The history has been fully loaded at least once (it stays cached after that).
    private(set) var loaded = false
    /// Prompts sent from this phone that the agent hasn't picked up yet.
    @ObservationIgnored private var storedPending: [PendingPrompt] = []
    private var pendingRevision = 0
    private(set) var pending: [PendingPrompt] {
        get {
            _ = pendingRevision
            return storedPending
        }
        _modify {
            defer { pendingRevision &+= 1 }
            yield &storedPending
        }
    }

    struct PendingPrompt: Identifiable, Hashable, Sendable {
        var id = UUID()
        let text: String
        var sent = Date()
        var statusAt: Date?
        var queued = false
        /// The Mac handed it to the agent (typed into its terminal); the agent
        /// submits it when it gets to it.
        var delivered = false
        var unconfirmed = false
        /// Written while the Mac wasn't connected: it goes when it is.
        var outbox = false
        /// Why the Mac refused it (session ended, not started through Styrman, …).
        var failed: String?
        var recalling = false
        var recallableOnMac = true
        var recallFailure: String?
        var recallRefused = false
        var reviewBatch: String?
        var startup = false

        /// Handed over a while ago and still not seen coming back: offer to dismiss
        /// it, whatever the reason (the last resort against a stuck bubble).
        var stale: Bool { delivered && Date().timeIntervalSince(statusAt ?? sent) > 60 }

        /// The id sent with it, which the Mac echoes back.
        var wireId: String { id.uuidString }

        var canRecall: Bool {
            queued && !delivered && !outbox && !startup && reviewBatch == nil && failed == nil && recallableOnMac && !recallRefused
                && recallFailure != "Already handed to the agent"
        }

        enum TypeNowAction: Equatable {
            case send
            case confirmMenu
        }

        func waitingReason(menuOpen: Bool, questionOpen: Bool = false) -> String? {
            guard queued, !delivered, failed == nil, !outbox, !startup,
                  reviewBatch == nil, !recallRefused else { return nil }
            if questionOpen { return "Waiting for an answer to the question" }
            return menuOpen ? "Waiting: a menu is open in the terminal" : "Waiting for the agent to finish"
        }

        func typeNowAction(allowed: Bool, menuOpen: Bool) -> TypeNowAction? {
            guard allowed, canRecall, !recalling else { return nil }
            return menuOpen ? .confirmMenu : .send
        }

        var statusLabel: String {
            if reviewBatch != nil { return "The agent may already have this prompt. Check before retrying." }
            if recallRefused { return recallFailure ?? "Couldn't recall the prompt." }
            if let failed { return "Not sent: \(failed)" }
            if outbox { return "Sends when your Mac is connected" }
            if delivered || queued {
                let status = delivered ? "Handed to agent" : "Queued on Mac"
                let time = (statusAt ?? sent).formatted(date: .omitted, time: .shortened)
                return "\(status) · \(time)"
            }
            if unconfirmed { return "Delivery unconfirmed" }
            return "Sending…"
        }
    }

    func applyPromptReviews(_ reviews: [PromptReview]) {
        let promptIds = Set(reviews.flatMap(\.promptIds))
        let previous = pending.filter { $0.reviewBatch != nil }
        pending.removeAll { prompt in
            guard !prompt.recallRefused else { return false }
            return prompt.reviewBatch != nil || promptIds.contains(prompt.wireId)
                || (prompt.startup && reviews.contains {
                    $0.includesAnonymous == true && $0.text.contains(prompt.text)
                })
        }
        for review in reviews {
            var prompt = previous.first { $0.reviewBatch == review.batch }
                ?? PendingPrompt(text: review.text)
            prompt.reviewBatch = review.batch
            pending.append(prompt)
        }
    }

    func promptReviewBatch(for id: UUID) -> String? {
        pending.first { $0.id == id }?.reviewBatch
    }

    private func pendingIndex(id: String?, text: String, where ok: (PendingPrompt) -> Bool) -> Int? {
        if let id { return pending.firstIndex { $0.wireId == id && !$0.recallRefused && ok($0) } }
        return pending.firstIndex {
            $0.failed == nil && !$0.recallRefused && $0.reviewBatch == nil && $0.text == text && ok($0)
        }
    }

    func markUnconfirmed(_ id: UUID) {
        if let i = pending.firstIndex(where: { $0.id == id && !$0.recallRefused && !$0.queued && !$0.delivered && $0.failed == nil }) {
            pending[i].unconfirmed = true
        }
    }

    /// The connection went before the Mac answered: whatever was on its way may not
    /// have arrived, and goes again (same id) once it's back.
    func markInFlightUnconfirmed() {
        for i in pending.indices
        where pending[i].reviewBatch == nil && !pending[i].recallRefused && !pending[i].queued && !pending[i].delivered && pending[i].failed == nil && !pending[i].outbox {
            pending[i].unconfirmed = true
        }
    }

    func markDelivered(_ text: String, id: String? = nil, at: Date = .now) {
        if let i = pendingIndex(id: id, text: text, where: { !$0.delivered }) {
            pending[i].delivered = true
            pending[i].statusAt = at
            pending[i].unconfirmed = false
        }
    }

    @discardableResult
    func addPending(_ text: String, outbox: Bool = false) -> UUID {
        var prompt = PendingPrompt(text: text)
        prompt.outbox = outbox
        pending.append(prompt)
        return prompt.id
    }

    func addStartupPending(_ text: String) {
        var prompt = PendingPrompt(text: text)
        prompt.startup = true
        prompt.queued = true
        pending.append(prompt)
    }

    /// Some prompt still has to go (again) once the Mac is back.
    var hasResendable: Bool { pending.contains { $0.outbox || $0.unconfirmed } }

    /// Keep a send's subscription through the transcript echo, even after
    /// the Mac queues it or hands it to the agent.
    var hasOutstandingPrompt: Bool {
        pending.contains { !$0.startup && !$0.recallRefused && $0.reviewBatch == nil && $0.failed == nil }
    }

    /// A prompt kept on the phone from before the app last quit, with its id.
    func restore(id: UUID, text: String, unconfirmed: Bool, failed: String? = nil) {
        guard !pending.contains(where: { $0.id == id }) else { return }
        var p = PendingPrompt(text: text)
        p.id = id
        p.outbox = failed == nil && !unconfirmed
        p.unconfirmed = failed == nil && unconfirmed
        p.failed = failed
        pending.append(p)
    }

    /// Prompts to send (again) now that the Mac is back: written offline, or sent
    /// without hearing back. The Mac knows their ids, so one it already took isn't
    /// taken twice.
    func takeResendable(includeUnconfirmed: Bool = true) -> [PendingPrompt] {
        var out: [PendingPrompt] = []
        for i in pending.indices where pending[i].outbox || (includeUnconfirmed && pending[i].unconfirmed) {
            pending[i].outbox = false
            pending[i].unconfirmed = false
            pending[i].failed = nil
            out.append(pending[i])
        }
        return out
    }

    /// Ready to go again (Retry): the same prompt, the same id.
    func prepareRetry(_ id: UUID) -> PendingPrompt? {
        guard let i = pending.firstIndex(where: { $0.id == id && !$0.recallRefused }) else { return nil }
        pending[i].outbox = false
        pending[i].unconfirmed = false
        pending[i].failed = nil
        return pending[i]
    }

    func markQueued(_ text: String, id: String? = nil, at: Date = .now) {
        if let i = pendingIndex(id: id, text: text, where: { !$0.queued && !$0.delivered }) {
            pending[i].queued = true
            pending[i].statusAt = at
            pending[i].unconfirmed = false
        }
    }

    func beginRecall(_ id: UUID) -> PendingPrompt? {
        guard let i = pending.firstIndex(where: { $0.id == id && $0.canRecall && !$0.recalling }) else { return nil }
        pending[i].recalling = true
        pending[i].recallFailure = nil
        return pending[i]
    }

    func restoreRecall(_ id: UUID, text: String) {
        guard !pending.contains(where: { $0.id == id }) else { return }
        var prompt = PendingPrompt(text: text)
        prompt.id = id
        prompt.queued = true
        prompt.recalling = true
        pending.append(prompt)
    }

    func finishRecall(id: String, recalled: Bool, reason: String?, retryable: Bool = false) {
        guard let i = pending.firstIndex(where: { $0.wireId == id }) else { return }
        if recalled {
            pending.remove(at: i)
        } else {
            pending[i].recalling = retryable
            pending[i].recallFailure = reason ?? "Couldn't recall the prompt."
        }
    }

    func keepRefusedRecall(_ id: UUID, text: String, reason: String) {
        var copy = PendingPrompt(text: text)
        copy.id = id
        copy.recallRefused = true
        copy.recallFailure = reason
        if let i = pending.firstIndex(where: { $0.id == id }) {
            pending[i] = copy
        } else {
            pending.append(copy)
        }
    }

    var pendingStatusIDs: [String] {
        pending.filter { !$0.startup && !$0.recallRefused && $0.reviewBatch == nil && ($0.queued || $0.delivered) }.map(\.wireId)
    }

    func applyPromptStatus(_ status: PromptQueueStatus, id: String) {
        guard let i = pending.firstIndex(where: { $0.wireId == id && !$0.recallRefused }) else { return }
        switch status {
        case .queued(_, let at, let recallable):
            pending[i].queued = true
            pending[i].delivered = false
            pending[i].unconfirmed = false
            if let at { pending[i].statusAt = at }
            pending[i].recallableOnMac = recallable
        case .handed(let at):
            pending[i].delivered = true
            pending[i].unconfirmed = false
            pending[i].statusAt = at
        case .gone:
            if !pending[i].recalling { pending.remove(at: i) }
        }
    }

    /// The Mac refused it. Returns whether it was one of this session's.
    @discardableResult
    func markFailed(id: String, _ message: String) -> Bool {
        guard let i = pending.firstIndex(where: { $0.wireId == id && !$0.recallRefused }) else { return false }
        pending[i].failed = message
        pending[i].unconfirmed = false
        pending[i].outbox = false
        return true
    }

    func dismissUnconfirmed(_ id: UUID) {
        pending.removeAll { $0.id == id && ($0.unconfirmed || $0.outbox || $0.failed != nil || $0.stale) }
    }

    /// Take a prompt back (to send it again).
    func removePending(_ id: UUID) -> PendingPrompt? {
        guard let i = pending.firstIndex(where: { $0.id == id }) else { return nil }
        return pending.remove(at: i)
    }

    /// The agent took a prompt: by the id the phone sent with it; else by its words
    /// (spacing may change); else, for a message from the phone, the oldest one the
    /// Mac handed over, so none is left hanging.
    /// Never one still waiting to go (the same words typed on the Mac aren't it), nor,
    /// when the message carries an id that isn't ours, any of ours.
    func dropPending(_ text: String, fromPhone: Bool = false, promptId: String? = nil,
                     eligible: Set<UUID>? = nil) {
        if let index = Self.pendingIndexToDrop(in: storedPending, text: text, fromPhone: fromPhone,
                                               promptId: promptId, eligible: eligible) {
            pending.remove(at: index)
        }
    }

    private static func pendingIndexToDrop(in pending: [PendingPrompt], text: String, fromPhone: Bool,
                                           promptId: String?, eligible: Set<UUID>? = nil) -> Int? {
        if let promptId {
            return pending.firstIndex { $0.wireId == promptId && !$0.recallRefused }
        }
        func canMatch(_ prompt: PendingPrompt) -> Bool {
            prompt.failed == nil && !prompt.recalling && !prompt.recallRefused
                && prompt.reviewBatch == nil && (eligible?.contains(prompt.id) ?? true)
        }
        let words = text.split(whereSeparator: \.isWhitespace)
        if let i = pending.firstIndex(where: { canMatch($0) && !$0.outbox && $0.text.split(whereSeparator: \.isWhitespace) == words }) {
            return i
        }
        guard fromPhone else { return nil }
        return pending.firstIndex { canMatch($0) && $0.delivered }
            ?? pending.firstIndex { canMatch($0) && $0.queued }
    }

    @ObservationIgnored private var toolIndex: [String: Int] = [:]
    @ObservationIgnored private var permissionIndex: [String: Int] = [:]
    @ObservationIgnored private var messageIndex: [String: Int] = [:]
    @ObservationIgnored private var reasoningIndex: Int?
    @ObservationIgnored private var reasoningNotes: [String: Int] = [:]
    @ObservationIgnored private var turnStartIndex = 0
    @ObservationIgnored private var turnEnded = false
    @ObservationIgnored private var reasoningSlotID: String?
    /// Presentation identity is independent of the recorded IDs used by speech,
    /// saved follow-ups and event replay.
    @ObservationIgnored private var rowAliases: [String: String] = [:]
    @ObservationIgnored private var projectedThrough: UInt64 = 0

    private enum ReplyPlacement {
        case before(String)
        case beforeTool(String)
        case end
    }

    /// Replay the placements already chosen for the newest window when paging.
    @ObservationIgnored private var replyPlacements: [UInt64: ReplyPlacement] = [:]
    /// When each tool call first showed up (to place text read from the transcript).
    @ObservationIgnored private var toolSeen: [String: Date] = [:]
    @ObservationIgnored private var planIndex: Int?
    /// The newest goal report, to mark its decision answered or replaced.
    @ObservationIgnored private var goalReportIndex: Int?

    init(sessionId: String) { self.sessionId = sessionId }

    /// What an edit approval would change. Codex approvals read off the terminal carry
    /// only the path, so they borrow the patch from the latest edit step for that file.
    func diffs(for permission: PermissionItem) -> [FileDiff]? {
        guard permission.tool.kind == .edit else { return nil }
        if let d = FileDiff.from(permission.tool) { return d }
        let paths = Set(permission.tool.locations ?? []).union([permission.tool.input["path"]?.string].compactMap { $0 })
        for item in items.reversed() {
            guard case .tool(_, let t) = item, t.tool.kind == .edit,
                  let d = FileDiff.from(t.tool) else { continue }
            let mine = Set(d.map(\.path)).union(t.tool.locations ?? [])
            if paths.isEmpty || !mine.isDisjoint(with: paths) || mine.contains(where: { m in paths.contains { $0.hasSuffix(m) || m.hasSuffix($0) } }) {
                return d
            }
        }
        return nil
    }

    @ObservationIgnored private var _hasContent = false

    /// Anything beyond start/share markers.
    var hasContent: Bool {
        _ = historyRefresh
        return _hasContent
    }

    /// The agent's latest reply (for reading aloud and walk mode). Observing it
    /// redraws only when a reply arrives or grows, not for every tool call.
    var latestReply: (id: String, text: String)? {
        _ = repliesRevision
        for item in storedItems.reversed() {
            if case .assistant(let id, let text, _) = item, !id.hasPrefix("live-") { return (id, text) }
        }
        return nil
    }

    var latestNonemptyReply: String? {
        _ = repliesRevision
        for case let .assistant(id, text, _) in storedItems.reversed()
        where !id.hasPrefix("live-") && !text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            return text
        }
        return nil
    }

    /// Only recorded answer changes invalidate the exchange sheet. Publish
    /// them on the same cadence as the history, without building conversation rows.
    private var answerRefresh = 0
    @ObservationIgnored private var answersRefreshedAt = Date.distantPast
    @ObservationIgnored private var cachedFullAnswers: (revision: Int, answers: Set<String>, full: [String: String])?

    func fullExchangeAnswers(for clipped: Set<String>) -> [String: String] {
        guard !clipped.isEmpty else { return [:] }
        let revision = answerRefresh
        if let cachedFullAnswers, cachedFullAnswers.revision == revision, cachedFullAnswers.answers == clipped {
            return cachedFullAnswers.full
        }
        let full = PeerExchange.fullAnswers(for: clipped, in: storedItems)
        cachedFullAnswers = (revision, clipped, full)
        return full
    }

    /// Tool calls that just arrived live, shown a moment later: the text the agent
    /// wrote before a tool often arrives just after it (Claude writes it to its
    /// transcript late), and would otherwise land above a card already on screen,
    /// splitting a group of steps apart: the conversation would jump.
    @ObservationIgnored private var holdUntil: [String: Date] = [:]
    @ObservationIgnored private var reveals = 0
    static let toolHold: Duration = .milliseconds(1300)

    struct ConversationHistory {
        let rows: [DisplayRow]
        /// The items the rows were made from (the text-first layout groups them by turn).
        let items: [TimelineItem]
        let exchanges: [PeerExchange]
        let openAsks: Set<String>
        let liveReply: LiveReply?
        let recordedIDs: [String: String]
    }

    @ObservationIgnored private var cachedHistory: (items: Int, reveals: Int, value: ConversationHistory)?
    @ObservationIgnored private var cachedTextRows: (items: Int, reveals: Int, working: Bool, value: [TextRow])?
    /// When `cachedHistory` was built, and whether a rebuild is already scheduled.
    @ObservationIgnored private var historyBuiltAt = Date.distantPast
    @ObservationIgnored private var historyRefreshPending = false
    /// Bumped when the history changed (items, or a held step let through), so views
    /// showing it redraw: at once in a small session, at most every `historyThrottle`
    /// in a big one.
    private var historyRefresh = 0
    /// Above this many items, the history is rebuilt at most every `historyThrottle`:
    /// each rebuild walks and copies every item, and a working agent adds several a
    /// second. In a session of thousands of items that kept the main thread busy:
    /// typing lagged and the conversation jumped.
    static let throttledAbove = 1000
    static let historyThrottle: TimeInterval = 0.25

    /// The text-first rows of `conversationHistory`, built once per change. The
    /// session view redraws for many reasons (any session's status changing); in a
    /// long session rebuilding these each time made typing and scrolling lag.
    func textRows(working: Bool) -> [TextRow] {
        let history = conversationHistory
        // Keyed by the history actually built, which may lag the newest items.
        let revision = cachedHistory?.items ?? historyItemsRevision
        let revealed = cachedHistory?.reveals ?? reveals
        if let cachedTextRows, cachedTextRows.items == revision, cachedTextRows.reveals == revealed,
           cachedTextRows.working == working {
            return cachedTextRows.value
        }
        let value = TextRow.rows(history.items, working: working)
        cachedTextRows = (revision, revealed, working, value)
        return value
    }

    /// Streaming text and status don't change the recorded history.
    var conversationHistory: ConversationHistory {
        _ = historyRefresh
        let revision = historyItemsRevision
        let revealed = reveals
        if let cachedHistory, cachedHistory.items == revision, cachedHistory.reveals == revealed {
            return cachedHistory.value
        }
        // A big session that changed a moment ago (new items or a step let through):
        // show what was built; `historyChanged` has a rebuild coming shortly.
        if let cachedHistory, storedItems.count > Self.throttledAbove,
           Date().timeIntervalSince(historyBuiltAt) < Self.historyThrottle {
            historyChanged()
            return cachedHistory.value
        }
        // Build both forms from the same snapshot. While a rebuild is throttled,
        // its previous snapshot still owns the live row and displays its text.
        let live = liveReply
        let snapshot = storedItems
        let turnStartIndex = self.turnStartIndex
        let followsUser: Bool = if turnStartIndex > 0, turnStartIndex <= snapshot.count,
                                   case .user = snapshot[turnStartIndex - 1] {
            true
        } else { false }
        if reasoningIndex == nil, reasoningSlotID == nil, isLive, !turnEnded,
           live != nil || followsUser || (_hasContent && snapshot.count > turnStartIndex) {
            reasoningSlotID = "reasoning-\(UUID())"
        }
        var visible: [TimelineItem] = []
        var recordedIDs: [String: String] = [:]
        visible.reserveCapacity(snapshot.count + 2)
        for i in 0...snapshot.count {
            if i == turnStartIndex, let id = reasoningSlotID, reasoningIndex == nil {
                visible.append(.reasoning(id: id, notes: []))
            }
            if i == liveReplyIndex, let live {
                visible.append(.assistant(id: live.id, text: "", at: .distantPast))
            }
            guard i < snapshot.count else { break }
            let item = snapshot[i]
            if case .tool(let id, _) = item, holdUntil[id] != nil { continue }
            if let alias = rowAliases[item.id] {
                switch item {
                case .assistant(_, let text, let at):
                    recordedIDs[alias] = item.id
                    visible.append(.assistant(id: alias, text: text, at: at))
                case .reasoning(_, let notes): visible.append(.reasoning(id: alias, notes: notes))
                default: visible.append(item)
                }
            } else {
                visible.append(item)
            }
        }
        let exchanges = PeerNote.exchanges(visible)
        let answered = Set(exchanges.map(\.askId))
        let items = Self.merged(visible.filter { !answered.contains($0.id) })
        let rows = DisplayRow.rows(items)
        let value = ConversationHistory(rows: rows, items: items, exchanges: exchanges,
                                        openAsks: PeerNote.openAsks(visible), liveReply: live, recordedIDs: recordedIDs)
        cachedHistory = (revision, revealed, value)
        // Tools only append, so the last item's sequence covers every tool
        // in this build. Reading the transport cursor would observe each event.
        if let tail = snapshot.last, let seq = UInt64(tail.id) {
            projectedThrough = max(projectedThrough, seq)
        }
        historyBuiltAt = Date()
        return value
    }

    private func projectionChanged() {
        historyItemsRevision &+= 1
        historyChanged()
    }

    /// The history changed: views showing it redraw now, or (a big session) once
    /// `historyThrottle` has passed since the last rebuild.
    private func historyChanged() {
        guard storedItems.count > Self.throttledAbove else {
            publishHistoryRefresh()
            return
        }
        guard !historyRefreshPending else { return }
        historyRefreshPending = true
        let wait = Self.historyThrottle - Date().timeIntervalSince(max(historyBuiltAt, answersRefreshedAt))
        Task { @MainActor [weak self] in
            if wait > 0 { try? await Task.sleep(for: .seconds(wait)) }
            guard let self else { return }
            self.historyRefreshPending = false
            self.publishHistoryRefresh()
        }
    }

    private func publishHistoryRefresh() {
        if answerRefresh != repliesRevision {
            // An exchange can follow this history even when no conversation builds its rows.
            if cachedFullAnswers != nil { answersRefreshedAt = .now }
            answerRefresh = repliesRevision
        }
        historyRefresh &+= 1
    }

    /// Back-to-back dividers ("Session started", "Shared with this phone") read as one line.
    private static func merged(_ items: [TimelineItem]) -> [TimelineItem] {
        var out: [TimelineItem] = []
        for item in items {
            if case .divider(_, let text, _) = item, case .divider(let id, let prev, let at)? = out.last {
                let both = prev == "Session started" && text.hasPrefix("Shared")
                    ? "Started and shared" : "\(prev) · \(text.prefix(1).lowercased() + text.dropFirst())"
                out[out.count - 1] = .divider(id: id, text: both, at: at)
            } else {
                out.append(item)
            }
        }
        return out
    }

    private func hold(_ id: String) {
        let until = Date().addingTimeInterval(1.3)
        holdUntil[id] = until
        Task { [weak self] in
            try? await Task.sleep(for: Self.toolHold + .milliseconds(20))
            guard let self, self.holdUntil[id] == until else { return }
            self.holdUntil[id] = nil
            self.reveals &+= 1
            self.historyChanged()
        }
    }

    /// Precompute `conversationHistory` ahead of opening this session.
    func warmHistory(textFirst: Bool = false, working: Bool = false) {
        if textFirst { _ = textRows(working: working) } else { _ = conversationHistory }
    }

    /// Whether a card for this request is in the timeline (open or answered).
    func hasPermission(_ request: String) -> Bool { permissionIndex[request] != nil }

    var openPermissions: [PermissionItem] {
        _ = permissionsRevision
        guard !restoredOffline, !permissionIndex.isEmpty else { return [] }
        return permissionIndex.values.filter { i in
            if i < storedItems.count, case .permission(_, let p) = storedItems[i] { return p.isOpen }
            return false
        }.sorted().compactMap { i in
            if case .permission(_, let p) = storedItems[i] { return p }
            return nil
        }
    }

    /// Cached history can be read offline. Reconcile its prompt IDs only once
    /// the daemon confirms the cursor, since this history could be stale.
    func restoreHistory(_ events: [Event], before: UInt64? = nil, through: UInt64? = nil) {
        guard lastSeq == 0, !events.isEmpty || (through ?? 0) > 0 else { return }
        restoredOffline = true
        acceptWindow(events, from: before ?? 1, through: through ?? events.last?.seq ?? 0, reconcilePending: false)
        loaded = true
    }

    func acceptWindow(_ events: [Event], from: UInt64, through: UInt64, reconcilePending: Bool = true) {
        historyBefore = from > 1 ? from : nil
        if from > 1 {
            let prompts = Set(pending.filter { !$0.outbox }.map(\.id))
            if !prompts.isEmpty { olderPromptReplay = (from, prompts) }
        }
        apply(events, reconcilePending: reconcilePending)
        lastSeq = through
    }

    /// Reuse the forward reducer so continuations of a tool, reply, plan, or
    /// reasoning note resolve exactly as they do during full replay. Publish
    /// only the rebuilt history; keep the live transport and composer intact.
    @discardableResult
    func prependHistory(_ page: [Event], before: UInt64, next: UInt64,
                        isCurrent: () -> Bool = { true }) async -> Bool {
        guard historyBefore == before, next > 0, next < before else { return false }
        let recordedCount = windowEvents.count
        let earlierRequests = windowEvents.prefix { $0.seq < next }
        let suffix = windowEvents.drop { $0.seq < before }
        var merged = Array(earlierRequests)
        merged.append(contentsOf: page)
        merged.append(contentsOf: suffix)
        let rebuilt = SessionTimeline(sessionId: sessionId)
        rebuilt.historyBefore = next > 1 ? next : nil
        rebuilt.replyPlacements = replyPlacements
        // Yield between batches so reading deeply into a conversation still
        // leaves room to apply live events and service the composer.
        let batchSize = 512
        for start in stride(from: 0, to: merged.count, by: batchSize) {
            if start > 0 {
                await Task.yield()
                guard isCurrent(), historyBefore == before else { return false }
            }
            rebuilt.apply(merged[start..<min(start + batchSize, merged.count)], reconcilePending: false)
        }
        guard isCurrent(), historyBefore == before else { return false }
        rebuilt.replyPlacements = replyPlacements
        rebuilt.apply(windowEvents.dropFirst(recordedCount), reconcilePending: false)
        keptPreviews.removeAll { kept in
            if rebuilt.storedItems.contains(where: {
                if case .assistant(_, let text, _) = $0 { Self.covers(kept.text, in: text) } else { false }
            }) { return true }
            let above = rebuilt.storedItems.firstIndex { $0.id == kept.after }
            rebuilt.insert(kept.row, at: above.map { $0 + 1 } ?? rebuilt.storedItems.count,
                           in: &rebuilt.storedItems)
            return false
        }

        // Rebase the provisional slot onto the prepended history, using its
        // neighbor in the old window (including a still-held tool).
        if liveReply != nil {
            let neighbor = storedItems.dropFirst(liveReplyIndex).first
            let index: Int?
            if case .tool(_, let tool) = neighbor, !tool.call.isEmpty {
                index = rebuilt.toolIndex[tool.call]
            } else {
                index = rebuilt.storedItems.firstIndex { $0.id == neighbor?.id }
            }
            let firstReplyIndex = rebuilt.reasoningIndex.map { $0 + 1 } ?? rebuilt.turnStartIndex
            liveReplyIndex = max(firstReplyIndex, index ?? rebuilt.storedItems.count)
        }
        if let reasoningSlotID, reasoningIndex == nil, let index = rebuilt.reasoningIndex {
            rowAliases[rebuilt.storedItems[index].id] = reasoningSlotID
        }
        if next == 1 { replyPlacements.removeAll() }

        // Install the rebuilt projection before any observer can read it.
        // The next layout needs these rows so ScrollViewReader can place the anchor.
        storedItems = rebuilt.storedItems
        historyItemsRevision &+= 1
        historyBuiltAt = .distantPast
        answersRefreshedAt = .distantPast
        toolIndex = rebuilt.toolIndex
        permissionIndex = rebuilt.permissionIndex
        messageIndex = rebuilt.messageIndex
        reasoningIndex = rebuilt.reasoningIndex
        reasoningNotes = rebuilt.reasoningNotes
        turnStartIndex = rebuilt.turnStartIndex
        turnEnded = rebuilt.turnEnded
        toolSeen = rebuilt.toolSeen
        planIndex = rebuilt.planIndex
        goalReportIndex = rebuilt.goalReportIndex
        _hasContent = rebuilt._hasContent
        followUpTurns = rebuilt.followUpTurns
        windowEvents = rebuilt.windowEvents

        if tasks != rebuilt.tasks { tasks = rebuilt.tasks }
        activity.restore(from: rebuilt.activity)
        followUpTurnRevision &+= 1
        permissionsRevision &+= 1
        repliesRevision &+= 1
        if latestReplyID != rebuilt.latestReplyID { latestReplyID = rebuilt.latestReplyID }
        itemsRevision &+= 1
        historyChanged()
        loadingEarlier = false
        historyBefore = rebuilt.historyBefore

        let pendingIDs = Set(pending.map(\.wireId))
        if !pendingIDs.isEmpty {
            for event in page {
                if case .userMessage(_, _, let id?) = event.kind, pendingIDs.contains(id) {
                    dropPending("", promptId: id)
                }
            }
        }
        if next == 1, let replay = olderPromptReplay {
            // Legacy user events may have no prompt ID. Match those in forward
            // order against messages that were pending when the window opened.
            for event in merged.prefix(while: { $0.seq < replay.before }) {
                if case .userMessage(let text, let fromPhone, nil) = event.kind {
                    dropPending(Self.unwrappedUserText(text), fromPhone: fromPhone, eligible: replay.prompts)
                }
            }
            olderPromptReplay = nil
        }
        return true
    }

    func resetHistory() {
        isLive = false
        loaded = false
        restoredOffline = false
        shrinkTask?.cancel()
        resetTurn(at: 0)
        rowAliases.removeAll()
        projectedThrough = 0
        replyPlacements.removeAll()
        repliesRevision &+= 1
        replaceItems([], refreshHistory: true)
        lastSeq = 0
        historyIncomplete = false
        cursorKnown = false
        historyBefore = nil
        loadingEarlier = false
        windowEvents.removeAll()
        olderPromptReplay = nil
        followUpTurns = FollowUpTurns()
        followUpTurnRevision &+= 1
        tasks = []
        thinkingSince = nil
        activity.reset()
        _hasContent = false
        toolIndex.removeAll()
        permissionIndex.removeAll()
        messageIndex.removeAll()
        toolSeen.removeAll()
        planIndex = nil
        goalReportIndex = nil
        holdUntil.removeAll()
        recentReplies.removeAll()
        lastPreview = nil
        keptPreviews.removeAll()
        repliedSincePreview = false
        endedWith = nil
        permissionsRevision &+= 1
        latestReplyID = nil
    }

    /// Apply a batch of events in one mutation of `@Observable` state so history
    /// pages don't invalidate observers once per event.
    func apply(_ events: some Collection<Event>, reconcilePending: Bool = true) {
        guard events.contains(where: { $0.seq > lastSeq }) else { return }
        var newItems = items
        var newPending = storedPending
        var newTasks = tasks
        var newLastSeq = lastSeq
        var newStatus = status
        var activityEvents: [Event] = []
        var itemsChanged = false
        var visibleItemsChanged = false
        let hadContent = _hasContent
        var tasksChanged = false
        var permissionsChanged = false
        var repliesChanged = false
        var followUpTurnChanged = false
        let previousPreviewID = liveReply?.id
        let previousReasoningSlot = reasoningSlotID

        for e in events where e.seq > newLastSeq {
            if historyBefore != nil { windowEvents.append(e) }
            let beforeWindow = historyBefore.map { e.seq < $0 } ?? false
            if !beforeWindow {
                activityEvents.append(e)
                if trackTask(e, into: &newTasks) { tasksChanged = true }
            }
            let promote = canPromotePreview(for: e, in: newItems, batch: events)
            if apply(e, items: &newItems, promotePreview: promote, status: &newStatus,
                     pending: &newPending, reconcilePending: reconcilePending) {
                itemsChanged = true
                if !visibleItemsChanged {
                    if case .toolCall(let call, _, _, _) = e.kind {
                        let id = toolIndex[call].map { newItems[$0].id } ?? "\(e.seq)"
                        visibleItemsChanged = holdUntil[id] == nil
                    } else {
                        visibleItemsChanged = true
                    }
                }
                switch e.kind {
                case .permissionRequested, .permissionResolved: permissionsChanged = true
                case .assistantMessage: repliesChanged = true
                default: break
                }
            }
            newLastSeq = e.seq
            if beforeWindow { continue }
            if case .assistantMessage(let id, _, _) = e.kind, let index = messageIndex[id] {
                retirePreview(for: newItems[index])
            }
            let previousTurn = followUpTurns.activeStart
            let previousReplayOutcome = followUpTurns.replayedOutcome
            let replyID: String?
            if case .assistantMessage(let id, _, _) = e.kind, let index = messageIndex[id] {
                replyID = newItems[index].id
            } else {
                replyID = nil
            }
            followUpTurns.record(e, replyID: replyID)
            if case .turnStarted = e.kind, followUpTurns.activeStart != previousTurn {
                // A hook can announce the same turn just after the user row.
                // Keep the slot already reserved directly under that prompt.
                let followsUser: Bool = if case .user = newItems.last { !turnEnded } else { false }
                if !followsUser {
                    if keepEndedPreview(at: e.at, in: &newItems) { itemsChanged = true; visibleItemsChanged = true }
                    resetTurn(at: newItems.count)
                }
            }
            if followUpTurns.activeStart != previousTurn || followUpTurns.replayedOutcome != previousReplayOutcome {
                followUpTurnChanged = true
            }
        }

        let slotChanged = previousPreviewID != liveReply?.id || previousReasoningSlot != reasoningSlotID
        // A held step doesn't change the recorded rows yet. In a long
        // conversation, rebuild once when it is revealed.
        let refreshHistory = slotChanged || (itemsChanged && (visibleItemsChanged || !hadContent
                              || newItems.count <= Self.throttledAbove))
        let pendingChanged = newPending != storedPending

        // Observation can synchronously read the timeline on any notification.
        // Commit the rows, their projection revision and the pending prompts first.
        if itemsChanged { storedItems = newItems }
        if pendingChanged { storedPending = newPending }
        if refreshHistory { historyItemsRevision &+= 1 }

        if repliesChanged { repliesRevision &+= 1 }
        if itemsChanged { itemsRevision &+= 1 }
        if refreshHistory { historyChanged() }
        if pendingChanged { pendingRevision &+= 1 }
        if permissionsChanged { permissionsRevision &+= 1 }
        if repliesChanged {
            let id = latestReply?.id
            if latestReplyID != id { latestReplyID = id }
        }
        if followUpTurnChanged { followUpTurnRevision &+= 1 }
        if tasksChanged { tasks = newTasks }
        if newLastSeq != lastSeq { lastSeq = newLastSeq }
        if newStatus != status { status = newStatus }
        for event in activityEvents { activity.note(event) }
    }

    private func append(_ item: TimelineItem, to items: inout [TimelineItem]) {
        if case .divider = item {} else { _hasContent = true }
        items.append(item)
    }

    /// Insert at `i`, keeping the position indexes right.
    private func insert(_ item: TimelineItem, at i: Int, in items: inout [TimelineItem]) {
        guard i < items.count else { return append(item, to: &items) }
        if case .divider = item {} else { _hasContent = true }
        items.insert(item, at: i)
        func shift(_ d: inout [String: Int]) { for (k, v) in d where v >= i { d[k] = v + 1 } }
        shift(&toolIndex); shift(&permissionIndex); shift(&messageIndex)
        if let p = planIndex, p >= i { planIndex = p + 1 }
        if let g = goalReportIndex, g >= i { goalReportIndex = g + 1 }
        if let r = reasoningIndex, r >= i { reasoningIndex = r + 1 }
        if liveReply != nil, liveReplyIndex > i { liveReplyIndex += 1 }
    }

    private func resetTurn(at start: Int) {
        reasoningIndex = nil
        reasoningNotes.removeAll()
        reasoningSlotID = nil
        turnStartIndex = start
        turnEnded = false
        endedWith = nil
        forgetPreview()
    }

    /// A recorded reply arrived or grew. The preview goes only if it is that text:
    /// a late record of an earlier block leaves a newer preview alone.
    private func retirePreview(for item: TimelineItem) {
        guard let live = liveReply, case .assistant(_, let text, _) = item else { return }
        if Self.covers(live.text, in: text) || endedWith.map({ Self.words($0) == Self.words(text) }) == true {
            forgetPreview()
        } else {
            repliedSincePreview = true
        }
    }

    /// Retire the preview at a turn's end if the record accounts for it. A stopped
    /// turn's unrecorded text stays, marked. Returns whether a row was added.
    private func turnEnd(reason: String, lastMessage: String?, at: Date, in items: inout [TimelineItem]) -> Bool {
        shrinkTask?.cancel()
        cancelPreviewDrop()
        endedWith = lastMessage.flatMap { $0.isEmpty ? nil : $0 }
        guard let live = liveReply else { return false }
        let replies = items[min(turnStartIndex, items.count)...].compactMap {
            if case .assistant(_, let text, _) = $0 { text } else { nil as String? }
        }
        if replies.contains(where: { Self.covers(live.text, in: $0) }) {
            forgetPreview()
        } else if reason == "interrupted" {
            return keepPreview(mark: "\n\n*Interrupted*", at: at, in: &items)
        } else if let last = endedWith {
            if replies.contains(where: { Self.words($0) == Self.words(last) }) { forgetPreview() }
        } else if repliedSincePreview {
            forgetPreview()
        }
        // Otherwise the record is still to come.
        return false
    }

    /// The next turn starts while the last one's text was never recorded.
    private func keepEndedPreview(at: Date, in items: inout [TimelineItem]) -> Bool {
        turnEnded && keepPreview(mark: "", at: at, in: &items)
    }

    private func keepPreview(mark: String, at: Date, in items: inout [TimelineItem]) -> Bool {
        guard let live = liveReply else { return false }
        let index = min(liveReplyIndex, items.count)
        let row = TimelineItem.assistant(id: live.id, text: live.text + mark, at: at)
        keptPreviews.append(KeptPreview(id: live.id, text: live.text, row: row,
                                        after: index > 0 ? items[index - 1].id : nil))
        forgetPreview()
        insert(row, at: index, in: &items)
        return true
    }

    private func recordReasoning(_ text: String, message: String, delta: Bool, key: String,
                                 in items: inout [TimelineItem]) -> Bool {
        let noteIndex = reasoningNotes[message]
        // Redacted reasoning reaches the app as empty text. Preserve spacing in
        // continuations of a visible note.
        guard !text.isEmpty,
              !text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty || (delta && noteIndex != nil)
        else { return false }

        if let i = reasoningIndex, case .reasoning(let id, var notes) = items[i] {
            if let noteIndex {
                notes[noteIndex] = delta ? notes[noteIndex] + text : text
            } else {
                reasoningNotes[message] = notes.count
                notes.append(text)
            }
            items[i] = .reasoning(id: id, notes: notes)
        } else {
            if let reasoningSlotID { rowAliases[key] = reasoningSlotID }
            insert(.reasoning(id: key, notes: [text]), at: turnStartIndex, in: &items)
            if liveReply != nil, liveReplyIndex == turnStartIndex {
                liveReplyIndex += 1
            }
            reasoningIndex = turnStartIndex
            reasoningNotes[message] = 0
        }
        return true
    }

    /// A hook can precede the transcript text the agent wrote just before the
    /// tool. Only cross a tool that is still held, or one replay hasn't shown.
    private func placeForTranscriptText(at: Date, in items: [TimelineItem]) -> Int {
        var i = items.count
        let start = liveReply == nil ? turnStartIndex : liveReplyIndex
        while i > start, case .tool(let id, let tool) = items[i - 1],
              let seen = toolSeen[tool.call], seen >= at.addingTimeInterval(-2),
              holdUntil[id] != nil || (!isLive && (UInt64(id) ?? 0) > projectedThrough) {
            i -= 1
        }
        return i
    }

    private func canPromotePreview(for event: Event, in items: [TimelineItem], batch: some Collection<Event>) -> Bool {
        guard let preview, case .assistantMessage(let id, let text, _) = event.kind,
              messageIndex[id] == nil, Self.covers(preview, in: text) else { return false }
        // Replacing an already-recorded row would move it. Also avoid claiming
        // text shared by several messages already known in this turn or batch.
        for case .assistant(_, let reply, _) in items[turnStartIndex...] {
            if Self.covers(preview, in: reply) { return false }
        }
        for later in batch where later.seq > event.seq {
            switch later.kind {
            case .userMessage, .turnStarted, .sessionStarted, .sessionEnded: return true
            case .assistantMessage(let other, let reply, _) where other != id && Self.covers(preview, in: reply):
                return false
            default: break
            }
        }
        return true
    }

    private static func unwrappedUserText(_ text: String) -> String {
        // Stored before styrd unwrapped Claude's long pastes.
        guard text.contains("<pasted_content id=") else { return text }
        return text.replacingOccurrences(of: #"<pasted_content id="\w+">\n?|\n?</pasted_content[^>]*>"#, with: "",
                                         options: .regularExpression)
            .trimmingCharacters(in: .whitespacesAndNewlines)
    }

    private static let permissionNoticePrefixes = [
        "Allowed by workspace rule", "Denied by workspace rule", "Allowed by your rule: ",
        "Allowed by a learned approval", "Night: allowed `", "Night: refused `",
        "Allowed by the night guard", "Denied by the night guard"
    ]

    private func apply(_ e: Event, items: inout [TimelineItem], promotePreview: Bool,
                       status: inout WorkStatus?, pending: inout [PendingPrompt], reconcilePending: Bool) -> Bool {
        let key = "\(e.seq)"
        switch e.kind {
        case .sessionStarted, .sessionEnded, .userMessage:
            _ = keepEndedPreview(at: e.at, in: &items)
            resetTurn(at: items.count + 1)
        case .turnEnded:
            // A final transcript record can still follow the turn-end hook.
            turnEnded = true
            status = nil
        default:
            break
        }
        switch e.kind {
        case .sessionStarted(_, _, let start):
            let text = switch start {
            case "resume": "Session resumed"
            case "fork": "Conversation forked"
            case "clear": "Conversation cleared"
            default: "Session started"
            }
            append(.divider(id: key, text: text, at: e.at), to: &items)
            return true
        case .sessionEnded:
            turnEnded = true
            status = nil
            append(.divider(id: key, text: "Session ended", at: e.at), to: &items)
            return true
        case .sharingChanged(let shared):
            append(.divider(id: key, text: shared ? "Shared with this phone" : "Sharing stopped", at: e.at), to: &items)
            return true
        case .userMessage(let raw, let fromPhone, let promptId):
            let text = Self.unwrappedUserText(raw)
            // Match by text too: if the Mac lost track (restart), the prompt we
            // typed comes back looking like terminal input.
            if reconcilePending, let index = Self.pendingIndexToDrop(in: pending, text: text, fromPhone: fromPhone,
                                                                    promptId: promptId) {
                pending.remove(at: index)
            }
            let appPrompt = e.appPromptRead && fromPhone && promptId != nil
            append(.user(id: key, text: text, fromPhone: fromPhone, at: e.at,
                         readAt: appPrompt && e.atMs > 0 ? e.at : nil), to: &items)
            return true
        case .assistantMessage(let id, let text, let delta):
            if let i = messageIndex[id], case .assistant(let iid, let old, let at) = items[i] {
                items[i] = .assistant(id: iid, text: delta ? old + text : text, at: at)
            } else {
                // A record arriving for a kept preview takes its row.
                if let k = keptPreviews.firstIndex(where: { Self.covers($0.text, in: text) }),
                   let i = items.firstIndex(where: { $0.id == keptPreviews[k].id }) {
                    rowAliases[key] = keptPreviews.remove(at: k).id
                    items[i] = .assistant(id: key, text: text, at: e.at)
                    messageIndex[id] = i
                    return true
                }
                let i: Int
                if promotePreview, let live = liveReply {
                    i = liveReplyIndex
                    rowAliases[key] = live.id
                    liveReply = nil
                } else if let placement = replyPlacements[e.seq] {
                    switch placement {
                    case .before(let id): i = items.lastIndex(where: { $0.id == id }) ?? items.count
                    case .beforeTool(let call):
                        if let index = toolIndex[call], index >= turnStartIndex { i = index } else { i = items.count }
                    case .end: i = items.count
                    }
                } else {
                    i = e.source == "transcript" ? placeForTranscriptText(at: e.at, in: items) : items.count
                }
                if historyBefore != nil, isLive || projectedThrough > 0 {
                    replyPlacements[e.seq] = if i == items.count {
                        .end
                    } else if case .tool(_, let tool) = items[i], !tool.call.isEmpty {
                        .beforeTool(tool.call)
                    } else {
                        .before(items[i].id)
                    }
                }
                insert(.assistant(id: key, text: text, at: e.at), at: i, in: &items)
                messageIndex[id] = i
            }
            return true
        case .reasoning(let id, let text, let delta):
            return recordReasoning(text, message: id, delta: delta, key: key, in: &items)
        case .toolCall(let call, let tool, let status, let output):
            let item = ToolItem(call: call, tool: tool, status: status, output: output)
            if !call.isEmpty, let i = toolIndex[call], case .tool(let iid, _) = items[i] {
                items[i] = .tool(id: iid, item)
            } else {
                if !call.isEmpty {
                    toolIndex[call] = items.count
                    toolSeen[call] = e.at
                }
                if isLive { hold(key) }
                append(.tool(id: key, item), to: &items)
            }
            return true
        case .permissionRequested(let request, let tool, let reason, let options, let expires, let decision, let commandComparison):
            permissionIndex[request] = items.count
            let exp = expires.map { Date(timeIntervalSince1970: Double($0) / 1000) }
            append(.permission(id: key, PermissionItem(request: request, tool: tool, reason: reason, options: options,
                                                      expiresAt: exp, requestedAt: e.at, decision: decision,
                                                      commandComparison: commandComparison)), to: &items)
            return true
        case .permissionResolved(let request, let outcome, let by, let decision):
            if let i = permissionIndex[request], case .permission(let iid, var p) = items[i] {
                p.resolution = (outcome, by)
                p.decision = decision
                items[i] = .permission(id: iid, p)
                return true
            }
            return false
        case .plan(let entries):
            if let i = planIndex, case .plan(let iid, _) = items[i] {
                items[i] = .plan(id: iid, entries)
            } else {
                planIndex = items.count
                append(.plan(id: key, entries), to: &items)
            }
            return true
        case .notice(let text, let warning):
            #if os(iOS)
            // Hook decisions append the request and resolution together, then
            // their notice. The native Mac still uses that notice for details.
            if e.source == "hook", e.seq > 2, case .permission(let id, let item) = items.last,
               !item.isOpen, item.decision != nil, id == String(e.seq - 2),
               Self.permissionNoticePrefixes.contains(where: { text.hasPrefix($0) }) {
                return false
            }
            #endif
            append(.notice(id: key, text: text, warning: warning, at: e.at), to: &items)
            return true
        case .fileShared(let f):
            append(.file(id: key, f), to: &items)
            return true
        case .checks(let brief):
            // The run's result replaces its "Checking…" row.
            if let i = items.lastIndex(where: { if case .checks(_, let b) = $0 { b.run == brief.run } else { false } }),
               case .checks(let iid, _) = items[i] {
                items[i] = .checks(id: iid, brief)
            } else {
                append(.checks(id: key, brief), to: &items)
            }
            return true
        case .goalReport(let report):
            if let i = goalReportIndex, case .goalReport(let iid, var card) = items[i] {
                card.superseded = true
                items[i] = .goalReport(id: iid, card)
            }
            goalReportIndex = items.count
            append(.goalReport(id: key, GoalReportItem(report: report)), to: &items)
            return true
        case .goalReportUpdate(let update):
            if let i = goalReportIndex, case .goalReport(let iid, var card) = items[i],
               card.report.reportId == update.reportId {
                card.apply(update)
                items[i] = .goalReport(id: iid, card)
            }
            return true
        case .error(let message, _):
            append(.notice(id: key, text: message, warning: true), to: &items)
            return true
        case .turnEnded(let reason, let lastMessage):
            return turnEnd(reason: reason, lastMessage: lastMessage, at: e.at, in: &items)
        case .turnStarted, .unknown, .taskEnded, .taskStarted:
            return false
        }
    }
}
