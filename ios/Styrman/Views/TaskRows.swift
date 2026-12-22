// Tasks for people in lists: the queue row, a folded group header, the team
// claim controls (Claim / Release / Hand off), and the sheet that opens a task:
// swipe tasks in the card deck screen, every other type in `TaskView`.

import SwiftUI

/// A task to open, with the Mac it lives on.
struct ActiveTask: Identifiable {
    let task: TaskSummary
    let connection: DaemonConnection
    var initialDetail: TaskDetail? = nil
    var id: String { task.id }
}

#if !os(macOS)
/// Opens one task: a swipe task in the existing deck screen, the rest in `TaskView`.
/// (The native Mac app has `MacTaskSheet`.)
struct TaskSheet: View {
    let task: TaskSummary
    var initialDetail: TaskDetail? = nil

    var body: some View {
        if task.kind == .swipe {
            DeckView(deckId: task.id, titleHint: task.title, viaTasks: true, initialDetail: initialDetail?.asDeckDetail)
        } else {
            TaskView(taskId: task.id, titleHint: task.title, initialDetail: initialDetail)
        }
    }
}
#endif

/// Resolves task pushes in either session layout, keeping the request pending while its Mac connects.
struct TaskNotificationRouting: ViewModifier {
    @Environment(Machines.self) private var machines
    let openTask: (ActiveTask) -> Void
    let openInbox: () -> Void

    private struct Lookup: Equatable {
        let request: Machines.RequestedTask
        let connected: [DaemonConnection]
        let waiting: Bool

        static func == (lhs: Self, rhs: Self) -> Bool {
            lhs.request == rhs.request && lhs.waiting == rhs.waiting
                && lhs.connected.map(ObjectIdentifier.init) == rhs.connected.map(ObjectIdentifier.init)
        }
    }

    private var lookup: Lookup? {
        guard let request = machines.requestedTask else { return nil }
        let candidates = machines.connections(forTask: request).filter { $0.humanTasksSupported != false }
        return Lookup(
            request: request,
            connected: candidates.filter { $0.state == .connected },
            waiting: candidates.contains { $0.state != .connected && $0.state != .unauthorized }
        )
    }

    func body(content: Content) -> some View {
        let lookup = lookup
        content.task(id: lookup) {
            guard let lookup else { return }
            let deadline = lookup.request.tappedAt.addingTimeInterval(TaskLookupPolicy.timeout)
            while !Task.isCancelled {
                if Date() >= deadline {
                    // Never opened in time: forget the tap rather than pop a sheet up much later.
                    if machines.requestedTask == lookup.request { machines.requestedTask = nil }
                    return
                }
                let (decision, active) = await resolve(lookup)
                // A newer tap or a connection change can arrive while the detail is loading.
                guard !Task.isCancelled, self.lookup == lookup else { return }
                switch decision {
                case .open:
                    machines.requestedTask = nil
                    if let active { openTask(active) } else { openInbox() }
                    return
                case .inbox:
                    machines.requestedTask = nil
                    openInbox()
                    return
                case .wait:
                    let left = deadline.timeIntervalSinceNow
                    try? await Task.sleep(for: .seconds(max(0.1, min(3, left))))
                }
            }
        }
    }

    private func resolve(_ lookup: Lookup) async -> (TaskLookupPolicy.Decision, ActiveTask?) {
        let found = await withTaskGroup(of: (Int, TaskLookupPolicy.Result, TaskDetail?).self) { group in
            for (index, connection) in lookup.connected.enumerated() {
                group.addTask { [id = lookup.request.id] in
                    do {
                        let detail = try await connection.fetchTask(id)
                        return (index, .found(open: detail.summary.isOpen), detail)
                    } catch {
                        return (index, TaskLookupPolicy.result(for: error), nil)
                    }
                }
            }
            var all: [(Int, TaskLookupPolicy.Result, TaskDetail?)] = []
            for await item in group { all.append(item) }
            return all.sorted { $0.0 < $1.0 }
        }
        let decision = TaskLookupPolicy.decide(
            found.map(\.1), offline: lookup.waiting, machineNamed: lookup.request.machine != nil
        )
        guard decision == .open,
              let hit = found.first(where: { $0.1 == .found(open: true) }), let detail = hit.2 else {
            return (decision, nil)
        }
        let connection = lookup.connected[hit.0]
        if lookup.request.claim, detail.summary.isOpen {
            // A failed claim (someone got it first) lands in `lastError`, the usual notice;
            // the task is shown either way, as it now stands.
            await connection.toggleTaskClaim(detail.summary, claim: true)
            if let fresh = try? await connection.fetchTask(detail.summary.id) {
                return (decision, ActiveTask(task: fresh.summary, connection: connection, initialDetail: fresh))
            }
        }
        return (decision, ActiveTask(task: detail.summary, connection: connection, initialDetail: detail))
    }
}

/// What a task push does after asking the Macs about the task. Only "not there" or "closed"
/// goes to the Inbox; timeouts, 5xx and dropped links keep the request and try again.
enum TaskLookupPolicy {
    static let timeout: TimeInterval = 60

    enum Result: Equatable, Sendable {
        case found(open: Bool)
        case notFound
        case failed
    }

    enum Decision: Equatable, Sendable { case open, inbox, wait }

    static func result(for error: Error) -> Result {
        if case QuickAnswer.Failure.status(404, _) = error { return .notFound }
        return .failed
    }

    /// `offline`: a candidate Mac is not connected yet. `machineNamed`: the push said which Mac,
    /// so a 404 from it is final even if others are offline.
    static func decide(_ results: [Result], offline: Bool, machineNamed: Bool) -> Decision {
        if results.contains(.found(open: true)) { return .open }
        if results.contains(.found(open: false)) { return .inbox }
        if results.contains(.failed) { return .wait }
        if offline && !(machineNamed && !results.isEmpty) { return .wait }
        return .inbox
    }
}


// MARK: - Claim rules

/// What the claim controls offer for a task on one Mac. Nothing outside team mode;
/// a claim by someone else only shows who has it.
struct TaskClaimActions: Equatable {
    var claim = false
    var release = false
    var handOff = false
    /// "Claimed by X" for someone else's claim.
    var claimedByOther: String?
    var claimedByMe = false

    var any: Bool { claim || release || handOff }

    static func of(_ task: TaskSummary, teamMode: Bool, canClaim: Bool, canReassign: Bool,
                   myPersonId: String?) -> TaskClaimActions {
        guard teamMode else { return TaskClaimActions() }
        var a = TaskClaimActions()
        if let claim = task.claim {
            if let myPersonId, claim.claimedBy == myPersonId {
                a.claimedByMe = true
                a.release = task.isOpen
                a.handOff = task.isOpen && canClaim
            } else {
                a.claimedByOther = claim.claimedByName
            }
        } else if task.isOpen {
            a.claim = canClaim
            // A shared task is claimed before it's handed off, unless an approver or owner does it.
            a.handOff = canClaim && canReassign
        }
        return a
    }
}

extension DaemonConnection {
    func taskClaimActions(_ task: TaskSummary) -> TaskClaimActions {
        TaskClaimActions.of(task, teamMode: teamModeSupported, canClaim: canClaimItems,
                            canReassign: canReassignClaims, myPersonId: currentTeamPerson?.id)
    }

    /// Claim or release, reporting a failure the usual way.
    func toggleTaskClaim(_ task: TaskSummary, claim: Bool) async {
        do {
            if claim { try await claimTask(task.id) } else { try await unclaimTask(task.id) }
        } catch {
            lastError = error.localizedDescription
        }
    }
}

// MARK: - Rows

struct TaskSummaryRow: View {
    let task: TaskSummary
    let machine: String?
    /// The current person on this Mac (for "Claimed by you"); nil outside team mode.
    var myPersonId: String? = nil
    var teamMode: Bool = false
    var inboxCard = false
    let open: () -> Void

    var body: some View {
        let now = Int64(Date().timeIntervalSince1970 * 1000)
        let overdue = task.isOverdue(nowMs: now)
        Button(action: open) {
            HStack(spacing: Theme.Spacing.md) {
                Image(systemName: task.kind.symbol)
                    .font(.title3)
                    .foregroundStyle(Theme.accent)
                    .frame(width: 34, height: 34)
                    .background(Theme.accent.opacity(0.12), in: RoundedRectangle(cornerRadius: 8, style: .continuous))

                VStack(alignment: .leading, spacing: 3) {
                    if !inboxCard || !Theme.selected.isCode {
                        Text(task.title)
                            .font(.subheadline.weight(.semibold))
                            .foregroundStyle(Theme.textPrimary)
                            .lineLimit(2)
                            .multilineTextAlignment(.leading)
                    }
                    Text(task.detailLine)
                        .font(.caption)
                        .foregroundStyle(Theme.textSecondary)
                        .lineLimit(1)
                    if let revised = task.revisedLine {
                        Text(revised)
                            .font(.caption)
                            .foregroundStyle(Theme.textPrimary)
                            .lineLimit(2)
                            .multilineTextAlignment(.leading)
                    }
                    statusLine(now: now, overdue: overdue)
                    if !task.kind.isKnown {
                        Text("Open it on the Mac, or update the app")
                            .font(.caption)
                            .foregroundStyle(Theme.attention)
                    }
                }

                Spacer(minLength: 4)

                Image(systemName: "chevron.right")
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(.tertiary)
            }
            .padding(Theme.Spacing.md)
            .frame(maxWidth: .infinity, alignment: .leading)
            .styrmanCard(accentBar: overdue ? Theme.error : Theme.accent, codeTitle: inboxCard ? task.title : nil)
        }
        .buttonStyle(.plain)
        .accessibilityLabel(accessibilityText(now: now))
    }

    @ViewBuilder
    private func statusLine(now: Int64, overdue: Bool) -> some View {
        let parts = statusParts(now: now)
        if !parts.isEmpty || machine?.isEmpty == false {
            HStack(spacing: 6) {
                if !task.isOpen {
                    Text(Self.stateText(task))
                        .foregroundStyle(Theme.textSecondary)
                } else if let due = task.dueMs {
                    Label(TaskDue.text(dueMs: due, nowMs: now), systemImage: overdue ? "exclamationmark.circle.fill" : "clock")
                        .labelStyle(.titleAndIcon)
                        .foregroundStyle(overdue ? Theme.error : Theme.textSecondary)
                        .fontWeight(overdue ? .semibold : .regular)
                }
                if teamMode, let claim = task.claim {
                    let mine = claim.claimedBy == myPersonId
                    HStack(spacing: 4) {
                        ClaimInitialsAvatar(name: claim.claimedByName, size: 16, highlight: mine)
                        Text(mine ? "Claimed by you" : "Claimed by \(claim.claimedByName)")
                            .lineLimit(1)
                    }
                    .foregroundStyle(Theme.textSecondary)
                }
                if let machine, !machine.isEmpty {
                    Text(machine)
                        .foregroundStyle(Theme.textSecondary)
                        .lineLimit(1)
                }
            }
            .font(.caption)
        }
    }

    private func statusParts(now: Int64) -> [String] {
        var parts: [String] = []
        if !task.isOpen { parts.append(Self.stateText(task)) }
        else if let due = task.dueMs { parts.append(TaskDue.text(dueMs: due, nowMs: now)) }
        if teamMode, let claim = task.claim {
            parts.append(claim.claimedBy == myPersonId ? "Claimed by you" : "Claimed by \(claim.claimedByName)")
        }
        return parts
    }

    private func accessibilityText(now: Int64) -> String {
        ([task.kind.displayName + " task: " + task.title, task.detailLine]
            + [task.revisedLine].compactMap { $0 } + statusParts(now: now))
            .joined(separator: ", ")
    }

    /// A returned task reads as "Returned" rather than "Cancelled".
    static func stateText(_ task: TaskSummary) -> String {
        task.returned != nil ? "Returned" : stateText(task.state)
    }

    static func stateText(_ state: DeckState) -> String {
        switch state {
        case .open: "Open"
        case .done: "Done"
        case .cancelled: "Cancelled"
        case .expired: "Expired"
        }
    }
}

/// Several open tasks, folded into one row: "3 tasks · 1 overdue".
struct TaskGroupHeader: View {
    let count: Int
    let overdue: Int
    let expanded: Bool
    let toggle: () -> Void

    var body: some View {
        Button(action: toggle) {
            HStack(spacing: Theme.Spacing.md) {
                Image(systemName: "tray.full.fill")
                    .font(.title3)
                    .foregroundStyle(Theme.accent)
                    .frame(width: 34, height: 34)
                    .background(Theme.accent.opacity(0.12), in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                HStack(spacing: 4) {
                    Text("\(count) tasks")
                        .foregroundStyle(Theme.textPrimary)
                    if overdue > 0 {
                        Text("· \(overdue) overdue")
                            .foregroundStyle(Theme.error)
                    }
                }
                .font(.subheadline.weight(.semibold))
                Spacer(minLength: 4)
                Image(systemName: "chevron.right")
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(.tertiary)
                    .rotationEffect(.degrees(expanded ? 90 : 0))
            }
            .padding(Theme.Spacing.md)
            .frame(maxWidth: .infinity, alignment: .leading)
            .styrmanCard(accentBar: overdue > 0 ? Theme.error : Theme.accent)
        }
        .buttonStyle(.plain)
        .accessibilityLabel(overdue > 0 ? "\(count) tasks, \(overdue) overdue" : "\(count) tasks")
        .accessibilityHint(expanded ? "Collapses the tasks" : "Shows the tasks")
    }
}

/// Claim / Release / Hand off as a row's swipe actions and context menu (team mode
/// only), plus an optional Hide. Swipe actions only work in a `List`; rows in a
/// scroll view (the Inbox) set `visibleMenu` for a "…" button with the same actions.
struct TaskRowActions: ViewModifier {
    let task: TaskSummary
    let connection: DaemonConnection
    let handOff: () -> Void
    var hide: (() -> Void)? = nil
    var visibleMenu = false
    /// Swipe tasks are card decks underneath (same id), so they share by link too.
    #if !os(macOS)
    @State private var sharing = DeckSharing()
    #endif

    /// The daemon says which cards can be shared and which have a live link;
    /// an older daemon doesn't, so every swipe card offers both as before.
    private var shareable: Bool {
        #if os(macOS)
        false // the native Mac app has no deck sharing (DeckView is iOS/Catalyst)
        #else
        task.shareable ?? (task.kind == .swipe)
        #endif
    }
    private var stoppable: Bool { shareable && (task.shared ?? true) }

    func body(content: Content) -> some View {
        let actions = connection.taskClaimActions(task)
        content
            .swipeActions(edge: .leading) {
                if actions.claim {
                    Button("Claim", systemImage: "person.badge.plus") {
                        Task { await connection.toggleTaskClaim(task, claim: true) }
                    }
                    .tint(Theme.accent)
                }
                if actions.release {
                    Button("Release", systemImage: "person.badge.minus") {
                        Task { await connection.toggleTaskClaim(task, claim: false) }
                    }
                    .tint(.gray)
                }
                if actions.handOff {
                    Button("Hand off", systemImage: "arrow.right.circle", action: handOff)
                        .tint(.indigo)
                }
            }
            .swipeActions(edge: .trailing) {
                if let hide {
                    Button("Hide", systemImage: "eye.slash", action: hide)
                        .tint(.gray)
                }
            }
            .contextMenu { menuItems(actions) }
            #if !os(macOS)
            .modifier(DeckSharingPresentation(sharing: sharing, deckId: task.id, connection: connection))
            #endif
            .overlay(alignment: .topTrailing) {
                if visibleMenu, actions.any || hide != nil || shareable {
                    Menu { menuItems(actions) } label: {
                        Image(systemName: "ellipsis")
                            .font(.footnote.weight(.semibold))
                            .foregroundStyle(Theme.textSecondary)
                            .frame(width: 32, height: 28)
                            .contentShape(Rectangle())
                    }
                    .menuStyle(.button)
                    .buttonStyle(.plain)
                    .menuIndicator(.hidden)
                    .fixedSize()
                    .padding(.top, 2)
                    .padding(.trailing, 2)
                    .accessibilityLabel("Task actions")
                }
            }
    }

    @ViewBuilder
    private func menuItems(_ actions: TaskClaimActions) -> some View {
        if actions.claim {
            Button("Claim", systemImage: "person.badge.plus") {
                Task { await connection.toggleTaskClaim(task, claim: true) }
            }
        }
        if actions.release {
            Button("Release", systemImage: "person.badge.minus") {
                Task { await connection.toggleTaskClaim(task, claim: false) }
            }
        }
        if actions.handOff {
            Button("Hand off…", systemImage: "arrow.right.circle", action: handOff)
        }
        #if !os(macOS)
        if shareable {
            Button("Share link…", systemImage: "square.and.arrow.up") {
                Task { await sharing.share(task.id, title: task.title, on: connection) }
            }
            .disabled(sharing.busy)
            if stoppable {
                Button("Stop sharing", role: .destructive) {
                    sharing.confirmStop = true
                }
                .disabled(sharing.busy)
            }
        }
        #endif
        if let hide {
            Button("Hide", systemImage: "eye.slash", action: hide)
        }
    }
}

extension View {
    func taskRowActions(_ task: TaskSummary, connection: DaemonConnection, handOff: @escaping () -> Void,
                        hide: (() -> Void)? = nil, visibleMenu: Bool = false) -> some View {
        modifier(TaskRowActions(task: task, connection: connection, handOff: handOff, hide: hide,
                                visibleMenu: visibleMenu))
    }
}

/// The last row of the closed tasks: fetches the next, older page.
struct TaskShowOlderRow: View {
    let loading: Bool
    let action: () -> Void

    var body: some View {
        Button(action: action) {
            HStack(spacing: 8) {
                if loading { ProgressView().controlSize(.small) }
                Text("Show older")
                    .font(.subheadline.weight(.semibold))
                    .foregroundStyle(Theme.textSecondary)
                Spacer()
            }
            .padding(.horizontal, 4)
            .padding(.vertical, 6)
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .disabled(loading)
        .accessibilityLabel("Show older closed tasks")
    }
}

// MARK: - Claim bar and hand-off

/// The team strip on a task: who has it, and Claim / Release / Hand off. Shows
/// nothing outside team mode, and only "Claimed by X" for someone else's claim.
struct TaskClaimBar: View {
    @Environment(DaemonConnection.self) private var connection
    let task: TaskSummary
    let handOff: () -> Void
    /// Called with the new claim after Claim / Release.
    var changed: ((InboxClaim?) -> Void)? = nil

    @State private var busy = false

    var body: some View {
        let actions = connection.taskClaimActions(task)
        if connection.teamModeSupported, actions.any || actions.claimedByOther != nil || actions.claimedByMe {
            HStack(spacing: Theme.Spacing.sm) {
                if let claim = task.claim, let coverage = claim.coverage {
                    ClaimInitialsAvatar(name: coverage.coverName, size: 20,
                                        highlight: coverage.coverId == connection.currentTeamPerson?.id)
                    Text("\(coverage.coverName) covering for \(claim.claimedByName)")
                        .font(.caption.weight(.medium))
                        .foregroundStyle(Theme.textSecondary)
                        .lineLimit(1)
                } else if let other = actions.claimedByOther {
                    ClaimInitialsAvatar(name: other, size: 20)
                    Text("Claimed by \(other)")
                        .font(.caption.weight(.medium))
                        .foregroundStyle(Theme.textSecondary)
                        .lineLimit(1)
                } else if actions.claimedByMe {
                    ClaimInitialsAvatar(name: task.claim?.claimedByName ?? "", size: 20, highlight: true)
                    Text("Claimed by you")
                        .font(.caption.weight(.medium))
                        .foregroundStyle(Theme.textPrimary)
                } else {
                    Text("Unclaimed")
                        .font(.caption)
                        .foregroundStyle(Theme.textSecondary)
                }
                Spacer(minLength: 4)
                if busy { ProgressView().controlSize(.mini) }
                if actions.claim {
                    pill("Claim", symbol: "person.badge.plus") { await run(claim: true) }
                }
                if actions.release {
                    pill("Release", symbol: "person.badge.minus") { await run(claim: false) }
                }
                if actions.handOff {
                    Button(action: handOff) {
                        Label("Hand off…", systemImage: "arrow.right.circle")
                            .font(.caption.weight(.semibold))
                            .foregroundStyle(Theme.textPrimary)
                            .padding(.horizontal, 10)
                            .padding(.vertical, 5)
                            .background(Theme.bubble, in: Capsule())
                            .overlay(Capsule().strokeBorder(Theme.hairline, lineWidth: 1))
                    }
                    .buttonStyle(.plain)
                    .disabled(busy)
                }
            }
        }
    }

    private func pill(_ title: String, symbol: String, action: @escaping () async -> Void) -> some View {
        Button {
            Task { await action() }
        } label: {
            Label(title, systemImage: symbol)
                .font(.caption.weight(.semibold))
                .foregroundStyle(Theme.textPrimary)
                .padding(.horizontal, 10)
                .padding(.vertical, 5)
                .background(Theme.bubble, in: Capsule())
                .overlay(Capsule().strokeBorder(Theme.hairline, lineWidth: 1))
        }
        .buttonStyle(.plain)
        .disabled(busy)
    }

    private func run(claim: Bool) async {
        busy = true
        defer { busy = false }
        do {
            if claim {
                changed?(try await connection.claimTask(task.id))
            } else {
                try await connection.unclaimTask(task.id)
                changed?(nil)
            }
        } catch {
            connection.lastError = error.localizedDescription
        }
    }
}

/// "Return for revision": what to change, sent back to the agent that posted the task.
struct TaskReturnSheet: View {
    @Environment(DaemonConnection.self) private var connection
    @Environment(\.dismiss) private var dismiss
    let task: TaskSummary
    /// Called with the closed task.
    let done: (TaskSummary) -> Void

    @State private var reason = ""
    @State private var busy = false
    @State private var errorMessage: String?
    @FocusState private var focused: Bool

    var body: some View {
        let over = reason.unicodeScalars.count - TaskReturn.maxReason
        NavigationStack {
            Form {
                Section {
                    Text(task.title).font(.headline)
                }
                Section {
                    TextField("What should change?", text: $reason, axis: .vertical)
                        .lineLimit(2...6)
                        .focused($focused)
                        .accessibilityIdentifier("task-return-reason")
                } header: {
                    Text("Reason")
                } footer: {
                    if over > 0 {
                        Text("\(over) characters too long")
                            .foregroundStyle(Theme.error)
                    } else {
                        Text("This closes the task. The agent that posted it gets your reason and can post a revised one.")
                    }
                }
                if let errorMessage {
                    Section {
                        Label(errorMessage, systemImage: "exclamationmark.triangle.fill")
                            .foregroundStyle(Theme.error)
                    }
                }
            }
            .navigationTitle("Return for revision")
            .taskInlineTitle()
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Cancel") { dismiss() }
                        .keyboardShortcut(.cancelAction)
                }
                ToolbarItem(placement: .confirmationAction) {
                    if busy {
                        ProgressView()
                    } else {
                        Button("Return") { Task { await send() } }
                            .disabled(TaskReturn.sendable(reason) == nil)
                    }
                }
            }
        }
        .onAppear { focused = true }
    }

    private func send() async {
        guard let text = TaskReturn.sendable(reason), !busy else { return }
        busy = true
        errorMessage = nil
        defer { busy = false }
        do {
            done(try await connection.returnTask(task.id, reason: text))
            dismiss()
        } catch {
            errorMessage = error.localizedDescription
        }
    }
}

/// "Hand off to…": a teammate from this Mac's people (a team task: its workspace's
/// members) and an optional note.
struct TaskHandoffSheet: View {
    @Environment(DaemonConnection.self) private var connection
    @Environment(\.dismiss) private var dismiss
    let task: TaskSummary
    var done: ((InboxClaim) -> Void)? = nil

    @State private var personId = ""
    @State private var note = ""
    @State private var busy = false
    @State private var errorMessage: String?

    var body: some View {
        let candidates = connection.handoffCandidates(for: task)
        NavigationStack {
            Form {
                Section {
                    Text(task.title).font(.headline)
                }
                if candidates.isEmpty {
                    Section {
                        Text("Nobody else here can take this task.")
                            .foregroundStyle(Theme.textSecondary)
                    }
                } else {
                    Section("Hand off to") {
                        Picker("Teammate", selection: $personId) {
                            ForEach(candidates) { p in
                                Text("\(p.name) (\(p.role))").tag(p.id)
                            }
                        }
                        .pickerStyle(.inline)
                        .labelsHidden()
                    }
                    Section("Note (optional)") {
                        TextField("A word for your teammate…", text: $note, axis: .vertical)
                            .lineLimit(1...4)
                    }
                }
                if let errorMessage {
                    Section {
                        Label(errorMessage, systemImage: "exclamationmark.triangle.fill")
                            .foregroundStyle(Theme.error)
                    }
                }
            }
            .navigationTitle("Hand off")
            .taskInlineTitle()
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Cancel") { dismiss() }
                        .keyboardShortcut(.cancelAction)
                }
                ToolbarItem(placement: .confirmationAction) {
                    if busy {
                        ProgressView()
                    } else {
                        Button("Hand off") { Task { await send() } }
                            .disabled(personId.isEmpty || !candidates.contains { $0.id == personId })
                    }
                }
            }
        }
        .onAppear {
            if personId.isEmpty, let first = candidates.first { personId = first.id }
        }
    }

    private func send() async {
        busy = true
        defer { busy = false }
        do {
            let claim = try await connection.handOffTask(task.id, toPersonId: personId, note: note)
            done?(claim)
            dismiss()
        } catch {
            errorMessage = error.localizedDescription
        }
    }
}
