// Inbox: one text-first list of everything that needs you across all connected Macs —
// open approvals and questions first, then agents waiting with their latest answer,
// each with an inline reply box and a Done button that hides it until it changes again.

import SwiftUI

/// Remembers which sessions the user dismissed from the Inbox (`updatedMs` at the
/// time they tapped Done). A session reappears as soon as its `updatedMs` advances.
struct InboxCleared: Equatable {
    static let defaultsKey = "inbox.cleared"

    static let failedRunsKey = "inbox.clearedFailedRuns"

    private(set) var timestamps: [String: Int64]
    /// The failed checks run each cleared answer showed: a different failure shows it again.
    private(set) var failedRuns: [String: String]

    init(timestamps: [String: Int64] = [:], failedRuns: [String: String] = [:]) {
        self.timestamps = timestamps
        self.failedRuns = failedRuns
    }

    static func load(from defaults: UserDefaults = .standard) -> InboxCleared {
        guard let raw = defaults.dictionary(forKey: defaultsKey) else {
            return InboxCleared()
        }
        var map: [String: Int64] = [:]
        for (k, v) in raw {
            if let n = v as? NSNumber {
                map[k] = n.int64Value
            }
        }
        return InboxCleared(timestamps: map,
                            failedRuns: defaults.dictionary(forKey: failedRunsKey) as? [String: String] ?? [:])
    }

    func save(to defaults: UserDefaults = .standard) {
        let boxed = timestamps.mapValues { NSNumber(value: $0) }
        defaults.set(boxed, forKey: Self.defaultsKey)
        defaults.set(failedRuns, forKey: Self.failedRunsKey)
    }

    func isCleared(sessionId: String, updatedMs: Int64) -> Bool {
        guard let seen = timestamps[sessionId] else { return false }
        return updatedMs <= seen
    }

    /// Done marks saved on the Macs, added to what this device cleared. For showing only,
    /// never saved here: Undo on any device removes the Mac's mark.
    func merging(_ marks: [String: Int64]) -> InboxCleared {
        var out = self
        for (id, turn) in marks { out.timestamps[id] = max(out.timestamps[id] ?? 0, turn) }
        return out
    }

    func merging(_ marks: [DoneMark]) -> InboxCleared {
        var out = self
        for m in marks where m.turnMs >= (out.timestamps[m.session] ?? 0) {
            out.timestamps[m.session] = m.turnMs
            out.failedRuns[m.session] = m.failedRun
        }
        return out
    }

    /// Take a Done back on this device: back to what it was before (or nothing).
    mutating func undo(sessionId: String, previous: Int64?, previousFailedRun: String? = nil,
                       saveTo defaults: UserDefaults? = .standard) {
        timestamps[sessionId] = previous
        failedRuns[sessionId] = previous == nil ? nil : previousFailedRun
        if let defaults { save(to: defaults) }
    }

    /// Whether Done hides this session: its own turn only, and not a failed check it hadn't seen.
    func isCleared(_ session: SessionSummary) -> Bool {
        guard let seen = timestamps[session.id] else { return false }
        return DoneRule.hides(turnMs: seen, failedRun: failedRuns[session.id], session: session)
    }

    mutating func markDone(sessionId: String, updatedMs: Int64, failedRun: String? = nil,
                           saveTo defaults: UserDefaults? = .standard) {
        timestamps[sessionId] = updatedMs
        failedRuns[sessionId] = failedRun
        if let defaults { save(to: defaults) }
    }
}

/// A Done tap that can still be taken back (the Undo bar).
struct DoneUndo: Equatable {
    let session: String
    let title: String
    /// What this device had cleared before, to put back.
    let previous: Int64?
    let previousFailedRun: String?
    /// The turn this tap cleared: Undo removes only that turn's mark on the Mac.
    let turnMs: Int64
    let at: Date
}

enum InboxDone {
    /// Clear `session`'s answer: here at once, then on its Mac for every device.
    @MainActor
    static func mark(_ session: SessionSummary, cleared: inout InboxCleared, undo: inout DoneUndo?,
                     machines: Machines) {
        let previous = cleared.timestamps[session.id]
        let previousRun = cleared.failedRuns[session.id]
        let turn = session.doneTurnMs
        let failedRun = DoneRule.failedRun(of: session)
        cleared.markDone(sessionId: session.id, updatedMs: turn, failedRun: failedRun,
                         saveTo: machines.isDemo ? nil : .standard)
        undo = DoneUndo(session: session.id, title: InboxLabel.primary(session), previous: previous,
                        previousFailedRun: previousRun, turnMs: turn, at: Date())
        if !machines.isDemo {
            machines.connection(for: session.id).markDone(session: session.id, turnMs: turn, failedRun: failedRun)
        }
    }

    @MainActor
    static func undo(_ undo: DoneUndo, cleared: inout InboxCleared, machines: Machines) {
        cleared.undo(sessionId: undo.session, previous: undo.previous, previousFailedRun: undo.previousFailedRun,
                     saveTo: machines.isDemo ? nil : .standard)
        if !machines.isDemo {
            machines.connection(for: undo.session).undoDone(session: undo.session, turnMs: undo.turnMs)
        }
    }
}

/// "Marked Done · Undo", shown a few seconds after a Done tap.
private struct DoneUndoBar: View {
    let undo: DoneUndo
    let action: () -> Void

    var body: some View {
        HStack(spacing: Theme.Spacing.md) {
            Text("Marked \(undo.title) done")
                .font(.subheadline)
                .foregroundStyle(Theme.textPrimary)
                .lineLimit(1)
            Button("Undo", action: action)
                .buttonStyle(StyrmanSecondaryButtonStyle(fullWidth: false))
        }
        .padding(.horizontal, Theme.Spacing.lg)
        .padding(.vertical, Theme.Spacing.sm)
        .floatingSurface(.regularMaterial, in: Capsule())
        .padding(.bottom, Theme.Spacing.lg)
        .transition(.move(edge: .bottom).combined(with: .opacity))
    }
}

/// Two-line labeling for Inbox cards and Digest rows so the repo is always prominent.
enum InboxLabel {
    /// Folder's last path component, or nil when `cwd` is missing/root.
    static func repo(cwd: String?) -> String? {
        guard let raw = cwd?.trimmingCharacters(in: .whitespacesAndNewlines), !raw.isEmpty else {
            return nil
        }
        let stripped = raw.count > 1 ? raw.trimmingCharacters(in: CharacterSet(charactersIn: "/")) : raw
        guard !stripped.isEmpty, stripped != "/" else { return nil }
        let last = (stripped as NSString).lastPathComponent
        return (last.isEmpty || last == "/") ? nil : last
    }

    private static func sessionTitle(_ session: SessionSummary) -> String? {
        if let name = session.name?.trimmingCharacters(in: .whitespacesAndNewlines), !name.isEmpty {
            return name
        }
        if let title = session.title?.trimmingCharacters(in: .whitespacesAndNewlines), !title.isEmpty {
            return title
        }
        return nil
    }

    /// Line 1: repo name from `cwd`, falling back to session name/title (or agent name).
    static func primary(_ session: SessionSummary) -> String {
        if let r = repo(cwd: session.cwd) { return r }
        if let t = sessionTitle(session) { return t }
        return session.agent.displayName
    }

    /// Line 2 (before the relative time): agent · session name/title (when different from
    /// repo) · machine name (when several machines are paired).
    static func secondary(_ session: SessionSummary, machine: String? = nil) -> String {
        var parts = [session.agent.displayName]
        if let r = repo(cwd: session.cwd),
           let t = sessionTitle(session),
           t.caseInsensitiveCompare(r) != .orderedSame {
            parts.append(t)
        }
        if let m = machine?.trimmingCharacters(in: .whitespacesAndNewlines), !m.isEmpty {
            parts.append(m)
        }
        return parts.joined(separator: " · ")
    }
}

/// Pure filtering and ordering for the Inbox list.
enum InboxFilter {
    static func visible(
        _ sessions: [SessionSummary],
        openPermissions: Set<String> = [],
        cleared: InboxCleared
    ) -> [SessionSummary] {
        visible(sessions, cleared: cleared) { openPermissions.contains($0.id) }
    }

    static func visible(
        _ sessions: [SessionSummary],
        cleared: InboxCleared,
        hasOpenPermission: (SessionSummary) -> Bool
    ) -> [SessionSummary] {
        sessions
            .compactMap { s -> (session: SessionSummary, urgent: Bool)? in
                guard s.shared, s.status != .done, s.status.needsUser else { return nil }
                let urgent = hasOpenPermission(s) || s.status == .needsApproval
                // Done clears one finished answer, never a pending decision.
                guard urgent || !cleared.isCleared(s) else { return nil }
                // Helpers and workers answer other agents: here only when they ask you.
                guard (s.helperOf == nil && !s.worker) || urgent else { return nil }
                return (s, urgent)
            }
            .sorted { a, b in
                if a.urgent != b.urgent { return a.urgent }
                if a.urgent && a.session.waitingOn.count != b.session.waitingOn.count {
                    return a.session.waitingOn.count > b.session.waitingOn.count
                }
                if a.session.updatedMs != b.session.updatedMs { return a.session.updatedMs > b.session.updatedMs }
                return a.session.id < b.session.id
            }
            .map(\.session)
    }
}

@MainActor
struct InboxProjection {
    let anyTeamMode: Bool
    let items: [SessionSummary]
    let openPermissions: [String: PermissionItem]
    let checkGroupsBySession: [String: ChecksFailureGroup]
    let checkGroupAnchors: Set<String>
    let openDeckEntries: [(deck: DeckSummary, connection: DaemonConnection)]
    let hiddenDeckEntries: [(deck: DeckSummary, connection: DaemonConnection)]
    let openTaskEntries: [(task: TaskSummary, connection: DaemonConnection)]
    let hiddenTaskEntries: [(task: TaskSummary, connection: DaemonConnection)]

    /// Just the session cards, for a saved view: no decks, tasks or jobs are read.
    init(sessionsOf machines: Machines, cleared: InboxCleared, claimFilter: InboxClaimFilter) {
        let connected = machines.all.filter { $0.state == .connected }
        let anyTeamMode = connected.contains { $0.teamModeSupported }
        self.anyTeamMode = anyTeamMode
        let (items, permissions) = Self.sessionCards(machines, connected: connected, anyTeamMode: anyTeamMode,
                                                     cleared: cleared, claimFilter: claimFilter)
        self.items = items
        openPermissions = permissions
        let checkGroups = Self.checkGroups(machines, items: items)
        checkGroupsBySession = checkGroups.groups
        checkGroupAnchors = checkGroups.anchors
        openDeckEntries = []
        hiddenDeckEntries = []
        openTaskEntries = []
        hiddenTaskEntries = []
    }

    /// Failed checks that share a cause on one Mac: the first session of each group is its anchor.
    private static func checkGroups(_ machines: Machines, items: [SessionSummary])
        -> (groups: [String: ChecksFailureGroup], anchors: Set<String>) {
        var groupsBySession: [String: ChecksFailureGroup] = [:]
        var shownByMachine: [ObjectIdentifier: Set<String>] = [:]
        var anchors: Set<String> = []
        for session in items {
            guard let brief = session.checks, brief.failure != nil else { continue }
            let connection = machines.connection(for: session.id)
            guard let group = connection.checkFailureGroup(session: session.id, brief: brief) else { continue }
            groupsBySession[session.id] = group
            if shownByMachine[ObjectIdentifier(connection), default: []].insert(group.key).inserted {
                anchors.insert(session.id)
            }
        }
        return (groupsBySession, anchors)
    }

    private static func sessionCards(
        _ machines: Machines, connected: [DaemonConnection], anyTeamMode: Bool,
        cleared: InboxCleared, claimFilter: InboxClaimFilter
    ) -> (items: [SessionSummary], permissions: [String: PermissionItem]) {
        var permissions: [String: PermissionItem] = [:]
        // What the owner cleared on the Macs, from any device, counts too.
        let cleared = cleared.merging(connected.flatMap { Array($0.doneMarks.values) })
        let sessions = InboxFilter.visible(connected.flatMap(\.sessions), cleared: cleared) { session in
            let connection = machines.connection(for: session.id)
            // A live request can arrive before the summary changes to Needs Approval.
            guard let permission = connection.existingTimeline(for: session.id)?.openPermissions.last else {
                return false
            }
            permissions[session.id] = permission
            return true
        }
        let items = anyTeamMode ? sessions.filter { session in
            let connection = machines.connection(for: session.id)
            return claimFilter.matches(
                claim: connection.claim(for: .session, itemId: session.id),
                myPersonId: connection.currentTeamPerson?.id
            )
        } : sessions
        return (items, permissions)
    }

    init(machines: Machines, cleared: InboxCleared, hiddenDeckIds: String, claimFilter: InboxClaimFilter) {
        let connected = machines.all.filter { $0.state == .connected }
        let anyTeamMode = connected.contains { $0.teamModeSupported }
        self.anyTeamMode = anyTeamMode
        let (items, permissions) = Self.sessionCards(machines, connected: connected, anyTeamMode: anyTeamMode,
                                                     cleared: cleared, claimFilter: claimFilter)
        self.items = items
        openPermissions = permissions
        let checkGroups = Self.checkGroups(machines, items: items)
        checkGroupsBySession = checkGroups.groups
        checkGroupAnchors = checkGroups.anchors

        let hidden = HiddenDecks.ids(hiddenDeckIds)
        let decks = machines.untaskedOpenDecks
        openDeckEntries = decks.filter { entry in
            !hidden.contains(entry.deck.id)
                && (!anyTeamMode || claimFilter.matches(
                    claim: entry.connection.claim(for: .deck, itemId: entry.deck.id),
                    myPersonId: entry.connection.currentTeamPerson?.id
                ))
        }
        hiddenDeckEntries = decks.filter { hidden.contains($0.deck.id) }

        let tasks = machines.openTasks
        openTaskEntries = tasks.filter { entry in
            !hidden.contains(entry.task.id)
                && (!anyTeamMode || claimFilter.matches(
                    claim: entry.task.claim,
                    myPersonId: entry.connection.currentTeamPerson?.id
                ))
        }
        hiddenTaskEntries = tasks.filter { hidden.contains($0.task.id) }
    }
}

struct InboxView: View {
    @Environment(Machines.self) private var machines
    let open: (String) -> Void
    var openJobSession: ((String, DaemonConnection) -> Void)? = nil
    var openDeck: ((DeckSummary, DaemonConnection) -> Void)? = nil
    var openTask: ((TaskSummary, DaemonConnection) -> Void)? = nil
    var initialClaimFilter: InboxClaimFilter = .all

    @State private var cleared = InboxCleared()
    @State private var doneUndo: DoneUndo?
    @State private var presentedDeck: (deck: DeckSummary, connection: DaemonConnection)?
    @AppStorage(HiddenDecks.key) private var hiddenDeckIds = ""
    @State private var showReviewedDecks = false
    @State private var showHiddenDecks = false
    @State private var presentedTask: ActiveTask?
    @State private var handoffTask: ActiveTask?
    @State private var showClosedTasks = false
    @State private var showHiddenTasks = false
    @State private var claimFilter: InboxClaimFilter = .all
    @State private var activeClaimTarget: ClaimTarget?
    @State private var selectedJob: JobRun?
    @State private var selectedBranch: SessionBranch?
    @State private var selectedBranchConnection: DaemonConnection?
    @State private var selectedJobConnection: DaemonConnection?
    // Saved views (this device only). With none selected the Inbox is as it always was.
    @State private var savedViews: [SavedInboxView] = []
    @State private var selectedViewId: String?
    @State private var editingView: SavedInboxView?
    /// The app's crashes, from each Mac where this device is the owner.
    @State private var crashCards: [CrashEntry] = []

    struct CrashEntry: Identifiable, Equatable {
        let connection: DaemonConnection
        let card: CrashCard
        var id: String { "\(ObjectIdentifier(connection).hashValue)-\(card.key)" }
        static func == (a: Self, b: Self) -> Bool { a.connection === b.connection && a.card == b.card }
    }

    private func pendingAdminEntries(anyTeamMode: Bool) -> [(request: AdminRequest, connection: DaemonConnection)] {
        machines.all
            .filter { $0.state == .connected && $0.isTeamOwner }
            .flatMap { c in
                c.adminRequests
                    .filter { $0.status == .pending }
                    .filter { req in
                        !anyTeamMode || claimFilter.matches(
                            claim: c.claim(for: .adminRequest, itemId: req.id),
                            myPersonId: c.currentTeamPerson?.id
                        )
                    }
                    .map { (request: $0, connection: c) }
            }
            .sorted { $0.request.createdMs > $1.request.createdMs }
    }

    private func openTaskEntry(_ task: TaskSummary, _ connection: DaemonConnection) {
        if let openTask {
            openTask(task, connection)
        } else {
            presentedTask = ActiveTask(task: task, connection: connection)
        }
    }

    /// Agents' suggested notes, on every Mac where this phone may decide them.
    private var noteProposalEntries: [(key: String, connection: DaemonConnection, note: Note)] {
        machines.all
            .filter { $0.state == .connected && $0.canDecideNotes }
            .flatMap { c in
                c.noteProposals.map { (key: "\(ObjectIdentifier(c).hashValue)-\($0.id)", connection: c, note: $0) }
            }
    }

    /// Offers to always allow what was just approved, on every Mac.
    private var allowSuggestionEntries: [(connection: DaemonConnection, pending: PendingAllowSuggestion)] {
        machines.all.flatMap { c in c.allowSuggestions.reversed().map { (connection: c, pending: $0) } }
    }

    /// Everything that needs you, as the Inbox has always shown it.
    private var allInbox: some View {
        let projection = InboxProjection(
            machines: machines, cleared: cleared, hiddenDeckIds: hiddenDeckIds, claimFilter: claimFilter
        )
        let anyTeamMode = projection.anyTeamMode
        let items = projection.items
        let catchUpInbox = machines.catchUpInbox
        let branchInbox = machines.branchInbox
        let jobInbox = machines.jobInbox
        let jobFileInbox = machines.jobFileInbox
        let shipInbox = machines.shipInbox
        let crashEntries = crashCards
        let allowSuggestionEntries = self.allowSuggestionEntries
        let noteProposalEntries = self.noteProposalEntries
        let digestEntries = machines.digestItems
        let pendingAdminEntries = self.pendingAdminEntries(anyTeamMode: anyTeamMode)
        let openDeckEntries = projection.openDeckEntries
        let doneDeckEntries = machines.untaskedRecentDoneDecks
        let hiddenDeckEntries = projection.hiddenDeckEntries
        let openTaskEntries = projection.openTaskEntries
        let closedTaskEntries = machines.closedTasks
        let hiddenTaskEntries = projection.hiddenTaskEntries
        let noTaskEntries = openTaskEntries.isEmpty && closedTaskEntries.isEmpty

        return Group {
            if !anyTeamMode && items.isEmpty && catchUpInbox.isEmpty && branchInbox.isEmpty && jobInbox.isEmpty && jobFileInbox.isEmpty && shipInbox.isEmpty && crashEntries.isEmpty && allowSuggestionEntries.isEmpty && noteProposalEntries.isEmpty && digestEntries.isEmpty && pendingAdminEntries.isEmpty && openDeckEntries.isEmpty
                && doneDeckEntries.isEmpty && hiddenDeckEntries.isEmpty && noTaskEntries && hiddenTaskEntries.isEmpty {
                // The walk-mode switch stays here: walking with nothing left is still on.
                VStack(spacing: Theme.Spacing.md) {
                    InboxWalkRow().padding(.horizontal, Theme.Spacing.lg).padding(.top, Theme.Spacing.md)
                    emptyState
                }
            } else {
                ScrollView {
                    LazyVStack(spacing: Theme.Spacing.md) {
                        InboxWalkRow()
                        ForEach(catchUpInbox, id: \.key) { entry in
                            CatchUpCard(summary: entry.summary, connection: entry.connection,
                                        machine: machines.several ? entry.connection.host : nil) { id in
                                if let openJobSession { openJobSession(id, entry.connection) }
                                else { open(id) }
                            }
                            .id(entry.summary.untilMs)
                        }
                        if anyTeamMode {
                            ForEach(machines.all, id: \.credentials?.deviceId) { connection in
                                ClaimCoverageControl(showHost: machines.several)
                                    .environment(connection)
                            }
                            Picker("Filter", selection: $claimFilter) {
                                ForEach(InboxClaimFilter.allCases) { mode in
                                    Text(mode.rawValue).tag(mode)
                                }
                            }
                            .pickerStyle(.segmented)
                        }
                        ForEach(allowSuggestionEntries, id: \.pending.suggestion.identity) { entry in
                            AllowSuggestionCard(connection: entry.connection, pending: entry.pending,
                                                machine: machines.several ? entry.connection.host : nil, inboxCard: true)
                        }
                        ForEach(noteProposalEntries, id: \.key) { entry in
                            NoteProposalCard(connection: entry.connection, note: entry.note,
                                             machine: machines.several ? entry.connection.host : nil, inboxCard: true)
                        }
                        if items.isEmpty && catchUpInbox.isEmpty && branchInbox.isEmpty && jobInbox.isEmpty && jobFileInbox.isEmpty && shipInbox.isEmpty && crashEntries.isEmpty && allowSuggestionEntries.isEmpty && noteProposalEntries.isEmpty && digestEntries.isEmpty && pendingAdminEntries.isEmpty && openDeckEntries.isEmpty
                            && doneDeckEntries.isEmpty && openTaskEntries.isEmpty {
                            ContentUnavailableView(
                                claimFilter == .mine ? "Nothing claimed by you"
                                    : claimFilter == .unclaimed ? "Everything is claimed"
                                    : "All caught up",
                                systemImage: "tray",
                                description: Text("Switch filter to see other team items.")
                            )
                            .padding(.top, 48)
                        }
                        ForEach(crashEntries) { entry in
                            CrashCardView(card: entry.card, connection: entry.connection,
                                          machine: machines.several ? entry.connection.host : nil,
                                          open: open,
                                          onDone: { crashCards.removeAll { $0.id == entry.id } })
                        }
                        ForEach(shipInbox, id: \.key) { entry in
                            ShipCard(card: entry.card, connection: entry.connection,
                                     machine: machines.several ? entry.connection.host : nil)
                        }
                        ForEach(jobFileInbox, id: \.key) { entry in
                            JobsFileBanner(connection: entry.connection, pending: entry.pending,
                                           machine: machines.several ? entry.connection.host : nil, inboxCard: true)
                                .padding(Theme.Spacing.lg)
                                .styrmanCard(accentBar: Theme.attention, codeTitle: entry.pending.headline)
                        }
                        ForEach(branchInbox, id: \.key) { entry in
                            let title = "\(entry.branch.agent.displayName) in \(entry.branch.repoName): its branch is ready"
                            Button {
                                selectedBranchConnection = entry.connection
                                selectedBranch = entry.branch
                            } label: {
                                Group {
                                    if Theme.selected.isCode {
                                        Image(systemName: "arrow.triangle.branch").accessibilityLabel(title)
                                    } else {
                                        Label(title, systemImage: "arrow.triangle.branch")
                                    }
                                }
                                .frame(maxWidth: .infinity, alignment: .leading)
                                .padding(Theme.Spacing.lg)
                                .styrmanCard(accentBar: Theme.attention, codeTitle: title)
                            }
                            .buttonStyle(.plain)
                        }
                        ForEach(jobInbox, id: \.key) { entry in
                            Button {
                                selectedJobConnection = entry.connection
                                selectedJob = entry.run
                            } label: {
                                JobRunRow(run: entry.run, machine: machines.several ? entry.connection.host : nil, inboxCard: true)
                                    .padding(Theme.Spacing.lg)
                                    .styrmanCard(accentBar: entry.run.outcome == .failed ? Theme.error : Theme.attention,
                                                 codeTitle: entry.run.rowTitle)
                            }
                            .buttonStyle(.plain)
                        }
                        ForEach(openDeckEntries, id: \.deck.id) { entry in
                            VStack(alignment: .leading, spacing: Theme.Spacing.sm) {
                                DeckSummaryRow(
                                    deck: entry.deck,
                                    machine: machines.several ? entry.connection.host : nil,
                                    connection: entry.connection,
                                    inboxCard: true
                                ) {
                                    if let openDeck {
                                        openDeck(entry.deck, entry.connection)
                                    } else {
                                        presentedDeck = entry
                                    }
                                }
                                if entry.connection.teamModeSupported {
                                    ClaimRowBar(
                                        kind: .deck,
                                        itemId: entry.deck.id,
                                        itemTitle: entry.deck.title
                                    ) {
                                        activeClaimTarget = ClaimTarget(
                                            kind: .deck,
                                            itemId: entry.deck.id,
                                            title: entry.deck.title,
                                            connection: entry.connection
                                        )
                                    }
                                    .environment(entry.connection)
                                    .padding(.horizontal, 4)
                                }
                            }
                        }
                        ForEach(openTaskEntries, id: \.task.id) { entry in
                            VStack(alignment: .leading, spacing: Theme.Spacing.sm) {
                                TaskSummaryRow(
                                    task: entry.task,
                                    machine: machines.several ? entry.connection.host : nil,
                                    myPersonId: entry.connection.currentTeamPerson?.id,
                                    teamMode: entry.connection.teamModeSupported,
                                    inboxCard: true
                                ) {
                                    openTaskEntry(entry.task, entry.connection)
                                }
                                .taskRowActions(entry.task, connection: entry.connection,
                                                handOff: { handoffTask = ActiveTask(task: entry.task, connection: entry.connection) },
                                                hide: {
                                                    withAnimation {
                                                        hiddenDeckIds = HiddenDecks.adding(entry.task.id, to: hiddenDeckIds)
                                                    }
                                                },
                                                visibleMenu: true)
                                TaskClaimBar(task: entry.task) {
                                    handoffTask = ActiveTask(task: entry.task, connection: entry.connection)
                                }
                                .environment(entry.connection)
                                .padding(.horizontal, 4)
                            }
                        }
                        if !closedTaskEntries.isEmpty {
                            DeckFold(title: "Closed tasks", count: closedTaskEntries.count, open: $showClosedTasks, noun: "")
                            if showClosedTasks {
                                ForEach(closedTaskEntries, id: \.task.id) { entry in
                                    TaskSummaryRow(
                                        task: entry.task,
                                        machine: machines.several ? entry.connection.host : nil,
                                        inboxCard: true
                                    ) {
                                        openTaskEntry(entry.task, entry.connection)
                                    }
                                    .opacity(0.8)
                                }
                                if machines.canShowOlderClosedTasks {
                                    TaskShowOlderRow(loading: machines.loadingOlderClosedTasks) {
                                        Task { await machines.showOlderClosedTasks() }
                                    }
                                }
                            }
                        }
                        if !hiddenTaskEntries.isEmpty {
                            DeckFold(title: "Hidden tasks", count: hiddenTaskEntries.count, open: $showHiddenTasks, noun: "")
                            if showHiddenTasks {
                                ForEach(hiddenTaskEntries, id: \.task.id) { entry in
                                    TaskSummaryRow(
                                        task: entry.task,
                                        machine: machines.several ? entry.connection.host : nil,
                                        inboxCard: true
                                    ) {
                                        openTaskEntry(entry.task, entry.connection)
                                    }
                                    .opacity(0.8)
                                    .contextMenu {
                                        Button("Show again", systemImage: "eye") {
                                            withAnimation {
                                                hiddenDeckIds = HiddenDecks.removing(entry.task.id, from: hiddenDeckIds)
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        // Reviewed decks stay reachable for a few days, to change an answer,
                        // folded away; so do hidden ones.
                        if !doneDeckEntries.isEmpty {
                            DeckFold(title: "Reviewed", count: doneDeckEntries.count, open: $showReviewedDecks)
                            if showReviewedDecks {
                                ForEach(doneDeckEntries, id: \.deck.id) { entry in
                                    DeckSummaryRow(
                                        deck: entry.deck,
                                        machine: machines.several ? entry.connection.host : nil,
                                        connection: entry.connection,
                                        inboxCard: true
                                    ) {
                                        if let openDeck {
                                            openDeck(entry.deck, entry.connection)
                                        } else {
                                            presentedDeck = entry
                                        }
                                    }
                                    .opacity(0.8)
                                }
                            }
                        }
                        if !hiddenDeckEntries.isEmpty {
                            DeckFold(title: "Hidden", count: hiddenDeckEntries.count, open: $showHiddenDecks)
                            if showHiddenDecks {
                                ForEach(hiddenDeckEntries, id: \.deck.id) { entry in
                                    DeckSummaryRow(
                                        deck: entry.deck,
                                        machine: machines.several ? entry.connection.host : nil,
                                        connection: entry.connection,
                                        isHidden: true,
                                        visibilityAction: {
                                            withAnimation {
                                                hiddenDeckIds = HiddenDecks.removing(entry.deck.id, from: hiddenDeckIds)
                                            }
                                        },
                                        inboxCard: true
                                    ) {
                                        if let openDeck {
                                            openDeck(entry.deck, entry.connection)
                                        } else {
                                            presentedDeck = entry
                                        }
                                    }
                                    .opacity(0.8)
                                }
                            }
                        }
                        ForEach(pendingAdminEntries, id: \.request.id) { entry in
                            AdminApprovalCard(
                                request: entry.request,
                                machine: machines.several ? entry.connection.host : nil,
                                openClaim: {
                                    activeClaimTarget = ClaimTarget(
                                        kind: .adminRequest,
                                        itemId: entry.request.id,
                                        title: entry.request.change.summary,
                                        connection: entry.connection
                                    )
                                }
                            )
                            .environment(entry.connection)
                        }
                        if !digestEntries.isEmpty && claimFilter == .all {
                            digestSection(digestEntries)
                        }
                        ForEach(items) { session in
                            let connection = machines.connection(for: session.id)
                            let machineName = machines.several && !connection.host.isEmpty ? connection.host : nil
                            let checkGroup = projection.checkGroupsBySession[session.id]
                            InboxCard(
                                session: session,
                                permission: projection.openPermissions[session.id],
                                machine: machineName,
                                checksGrouped: checkGroup != nil,
                                open: { open(session.id) },
                                openWaitingSession: open,
                                markDone: {
                                    withAnimation(Theme.Motion.snappy) {
                                        InboxDone.mark(session, cleared: &cleared, undo: &doneUndo, machines: machines)
                                    }
                                },
                                openClaim: {
                                    activeClaimTarget = ClaimTarget(
                                        kind: .session,
                                        itemId: session.id,
                                        title: InboxLabel.primary(session),
                                        connection: connection
                                    )
                                }
                            )
                            .environment(connection)
                            if let checkGroup, projection.checkGroupAnchors.contains(session.id) {
                                ChecksFailureGroupCard(group: checkGroup, connection: connection, open: open)
                            }
                        }
                    }
                    .padding(.horizontal, Theme.Spacing.lg)
                    .padding(.vertical, Theme.Spacing.md)
                    .frame(maxWidth: 720)
                    .frame(maxWidth: .infinity)
                }
            }
        }
    }

    var body: some View {
        let activeView = savedViews.first { $0.id == selectedViewId }
        Group {
            if let activeView {
                SavedViewList(view: activeView, cleared: $cleared, doneUndo: $doneUndo, claimFilter: $claimFilter,
                              activeClaimTarget: $activeClaimTarget, open: open)
            } else {
                allInbox
            }
        }
        .background(Theme.canvas)
        .overlay(alignment: .bottom) {
            if let undo = doneUndo {
                DoneUndoBar(undo: undo) {
                    withAnimation(Theme.Motion.snappy) {
                        InboxDone.undo(undo, cleared: &cleared, machines: machines)
                        doneUndo = nil
                    }
                }
                .task(id: undo) {
                    try? await Task.sleep(for: .seconds(6))
                    if !Task.isCancelled { withAnimation(Theme.Motion.snappy) { doneUndo = nil } }
                }
            }
        }
        .modifier(ShipFeed())
        // Crash cards: read again every minute while the Inbox is open.
        .task(id: machines.all.map(ObjectIdentifier.init)) {
            while !Task.isCancelled {
                await loadCrashes()
                try? await Task.sleep(for: .seconds(60))
            }
        }
        .navigationTitle(activeView?.name ?? "Inbox")
        .toolbar {
            ToolbarItem(placement: .primaryAction) { viewsMenu(active: activeView) }
        }
        .waitingSheet(item: $editingView) { view in
            SavedInboxViewEditor(
                initial: view,
                repoOptions: repoOptions,
                machineOptions: machines.all.map { InboxViewOption(id: $0.inboxMachineId, title: $0.host.isEmpty ? "This Mac" : $0.host) },
                save: { saved in
                    updateViews(SavedInboxViews.upserting(saved, in: savedViews))
                    selectedViewId = saved.id
                    editingView = nil
                },
                cancel: { editingView = nil }
            )
            .macSheet(width: 460, height: 560)
        }
        .waitingSheet(item: $selectedBranch) { branch in
            if let connection = selectedBranchConnection {
                NavigationStack {
                    VStack(alignment: .leading) {
                        SessionBranchBar(sessionId: branch.session)
                        if connection.session(branch.session) != nil {
                            Button("Open session") {
                                selectedBranch = nil
                                if let openJobSession { openJobSession(branch.session, connection) }
                                else { open(branch.session) }
                            }
                            .padding(.horizontal)
                        }
                        Spacer()
                    }
                    .navigationTitle("Own branch")
                    .toolbar {
                        ToolbarItem(placement: .cancellationAction) {
                            Button("Close") { selectedBranch = nil }
                        }
                    }
                }
                .environment(connection)
            }
        }
        .waitingSheet(item: $selectedJob) { run in
            if let connection = selectedJobConnection {
                JobRunSheet(connection: connection, runId: run.id, initialRun: run) { id, connection in
                    selectedJob = nil
                    if let openJobSession { openJobSession(id, connection) } else { open(id) }
                }
            }
        }
        .onAppear {
            for connection in machines.all { connection.getSessionBranches() }
            if !machines.isDemo { cleared = InboxCleared.load() }
            if !machines.isDemo { savedViews = SavedInboxViews.load() }
            claimFilter = initialClaimFilter
        }
        .onChange(of: claimFilter, initial: true) { _, filter in InboxWalk.shared.claimFilter = filter }
        .task {
            for c in machines.all where c.state == .connected && c.teamModeSupported {
                await c.refreshTeamState()
            }
            await machines.refreshDecks()
        }
        .waitingSheet(item: $activeClaimTarget) { target in
            ClaimDetailSheet(kind: target.kind, itemId: target.itemId, itemTitle: target.title)
                .environment(target.connection)
                .macSheet(width: 500, height: 560)
        }
        .waitingSheet(isPresented: Binding(
            get: { presentedDeck != nil },
            set: { if !$0 { presentedDeck = nil } }
        )) {
            if let entry = presentedDeck {
                DeckView(deckId: entry.deck.id, titleHint: entry.deck.title)
                    .environment(entry.connection)
                    .macSheet(width: 540, height: 700)
            }
        }
        .waitingSheet(item: $presentedTask) { active in
            TaskSheet(task: active.task)
                .environment(active.connection)
                .macSheet(width: 540, height: 700)
        }
        .waitingSheet(item: $handoffTask) { active in
            TaskHandoffSheet(task: active.task)
                .environment(active.connection)
                .macSheet(width: 460, height: 520)
        }
    }

    private func loadCrashes() async {
        guard !machines.isDemo else { return }
        var found: [CrashEntry] = []
        for connection in machines.all where connection.state == .connected {
            // Not the owner, or an older Mac: no cards, no error.
            if let cards = try? await connection.crashCards() {
                found += cards.map { CrashEntry(connection: connection, card: $0) }
            }
        }
        if found != crashCards { crashCards = found }
    }

    private var repoOptions: [InboxViewOption] {
        let names = Set(machines.all.flatMap(\.sessions).filter(\.shared).map { InboxViewKeys.repo($0) })
        return names.filter { !$0.isEmpty }.sorted().map { InboxViewOption(id: $0, title: $0) }
    }

    private func updateViews(_ views: [SavedInboxView]) {
        savedViews = views
        if !machines.isDemo { SavedInboxViews.save(views) }
    }

    /// In the navigation bar: All, a saved view, or save one.
    private func viewsMenu(active: SavedInboxView?) -> some View {
        Menu {
            Button { selectedViewId = nil } label: {
                if active == nil { Label("All", systemImage: "checkmark") } else { Text("All") }
            }
            ForEach(savedViews) { view in
                Button { selectedViewId = view.id } label: {
                    if view.id == active?.id { Label(view.name, systemImage: "checkmark") } else { Text(view.name) }
                }
            }
            Divider()
            Button("Save a view…", systemImage: "plus") { editingView = SavedInboxView(name: "") }
            if let active {
                Button("Edit “\(active.name)”…", systemImage: "pencil") { editingView = active }
                Button("Delete “\(active.name)”", systemImage: "trash", role: .destructive) {
                    selectedViewId = nil
                    updateViews(SavedInboxViews.removing(id: active.id, from: savedViews))
                }
            }
        } label: {
            Image(systemName: active == nil ? "line.3.horizontal.decrease.circle" : "line.3.horizontal.decrease.circle.fill")
        }
        .accessibilityLabel("Inbox view: \(active?.name ?? "All")")
        .accessibilityIdentifier("inbox-views-menu")
    }

    private func digestSection(_ digestEntries: [(item: DigestItem, session: SessionSummary?)]) -> some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack {
                if !Theme.selected.isCode {
                    Text("While you were away")
                        .font(.subheadline.weight(.semibold))
                        .foregroundStyle(Theme.textSecondary)
                }
                Spacer()
                Button("Clear") {
                    withAnimation(.snappy(duration: 0.22)) {
                        machines.clearDigest()
                    }
                }
                .font(.footnote.weight(.medium))
                .foregroundStyle(Theme.textSecondary)
                .buttonStyle(.plain)
            }
            .padding(.horizontal, 4)

            VStack(spacing: 0) {
                ForEach(Array(digestEntries.enumerated()), id: \.element.item.id) { idx, entry in
                    if idx > 0 {
                        Divider().padding(.leading, Theme.Spacing.lg)
                    }
                    let conn = machines.connection(for: entry.item.session)
                    let machineName = machines.several && !conn.host.isEmpty ? conn.host : nil
                    DigestRow(item: entry.item, session: entry.session, machine: machineName) {
                        open(entry.item.session)
                    }
                }
            }
            .styrmanCard(codeTitle: "While you were away")
        }
    }

    private var emptyState: some View {
        // Calm seas: a boat riding the swell.
        ContentUnavailableView {
            Label { Text("Nothing needs you") } icon: { SailingBoat(width: 110) }
        } description: {
            Text("Open approvals, questions, and answers waiting for a reply appear here.")
        }
    }
}

/// One session's card in the Inbox: header, open permission or latest answer, and
/// an inline reply box.
/// A folded group of decks in the Inbox: "Reviewed · 3", tap to open.
private struct DeckFold: View {
    let title: String
    let count: Int
    @Binding var open: Bool
    /// What the fold holds, for VoiceOver ("Reviewed decks, 3").
    var noun: String = "decks"

    var body: some View {
        Button {
            withAnimation(.snappy) { open.toggle() }
        } label: {
            HStack {
                Text("\(title) · \(count)")
                    .font(.subheadline.weight(.semibold))
                    .foregroundStyle(Theme.textSecondary)
                Spacer()
                Image(systemName: "chevron.right")
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(.tertiary)
                    .rotationEffect(.degrees(open ? 90 : 0))
            }
            .padding(.horizontal, 4)
            .padding(.vertical, 6)
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityLabel(noun.isEmpty ? "\(title), \(count)" : "\(title) \(noun), \(count)")
        .accessibilityHint(open ? "Hides them" : "Shows them")
    }
}

private struct InboxCard: View {
    @Environment(DaemonConnection.self) private var connection
    @Environment(\.dynamicTypeSize) private var dynamicTypeSize
    let session: SessionSummary
    let permission: PermissionItem?
    let machine: String?
    let checksGrouped: Bool
    let open: () -> Void
    let openWaitingSession: (String) -> Void
    let markDone: () -> Void
    let openClaim: () -> Void
    /// Inside a saved view: go on to the next card (nil when there is none).
    var next: (() -> Void)? = nil
    /// Inside a saved view: a reply, next step, approval or answer went out from this card.
    var answered: (() -> Void)? = nil

    @State private var reply = ""
    @State private var expanded = false
    /// The open request that was approved or answered from this card.
    @State private var answeredRequest: String?
    @State private var sent = false
    @State private var pickedStepsFor: String? = nil
    @State private var chosenStep: String? = nil

    private var latestAnswer: String? {
        connection.existingTimeline(for: session.id)?.latestReply?.text
    }

    /// The project's checks after this reply: a failure until they pass again;
    /// a pass or a run going on only when it's about the latest reply.
    private var inboxChecks: ChecksBrief? {
        guard !checksGrouped, let checks = session.checks else { return nil }
        if checks.isBad { return checks }
        return checks.startedMs + 2_000 >= (session.spokeMs ?? 0) ? checks : nil
    }

    private var updatedDate: Date {
        Date(timeIntervalSince1970: Double(session.updatedMs) / 1000)
    }

    private var canSend: Bool {
        session.acceptsPrompts
            && !reply.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
    }

    private func answeredFromCard(request: String) {
        answeredRequest = request
        answered?()
    }

    /// Something was sent from this card and it is not waiting on that request any more:
    /// the confirmation (also for a session that went back to waiting) offers Next.
    private var confirmed: Bool {
        sent || (answeredRequest != nil && permission == nil)
    }

    private func send() {
        let trimmed = reply.trimmingCharacters(in: .whitespacesAndNewlines)
        guard session.acceptsPrompts, !trimmed.isEmpty else { return }
        if connection.sendPrompt(session: session.id, text: trimmed) {
            reply = ""
            withAnimation(.snappy(duration: 0.2)) { sent = true }
        }
    }

    var body: some View {
        let tint = Theme.color(for: session.agent)

        VStack(alignment: .leading, spacing: Theme.Spacing.md) {
            // Says why the card is here, when that is turned on (Settings > Try).
            if Experiments.inboxApprovalLine, permission != nil {
                Label("Needs approval", systemImage: "hand.raised.fill")
                    .font(.caption2.weight(.medium))
                    .foregroundStyle(Theme.attention)
            }
            header(tint: tint)

            InboxUnblocks(waitingOn: session.waitingOn, connection: connection, open: openWaitingSession)

            if let p = permission {
                Divider().overlay(Theme.hairline)
                Group {
                    if p.isQuestion {
                        QuestionCard(item: p, sessionId: session.id, pinned: true,
                                     onAnswered: { answeredFromCard(request: p.request) })
                    } else if p.isTerminalWait {
                        TerminalWaitingCard(item: p, sessionId: session.id, agent: session.agent)
                    } else {
                        PermissionCard(
                            item: p,
                            title: displayTitle(p.tool, cwd: session.cwd),
                            sessionId: session.id,
                            cwd: session.cwd,
                            pinned: true,
                            embedded: true,
                            onAnswered: { answeredFromCard(request: p.request) }
                        )
                    }
                }
                .id(p.request)
            } else {
                answerBody
            }

            if session.acceptsPrompts {
                replyBar
            } else if permission == nil {
                Text("Can’t take a reply from the phone. Open the session to read more.")
                    .font(.footnote)
                    .foregroundStyle(Theme.textSecondary)
                    .fixedSize(horizontal: false, vertical: true)
            }

            if confirmed, let next {
                Button("Next", systemImage: "arrow.down", action: next)
                    .font(.footnote.weight(.semibold))
                    .foregroundStyle(Theme.accent)
                    .buttonStyle(.plain)
                    .accessibilityIdentifier("inbox-next")
            }

            if connection.teamModeSupported {
                Divider().overlay(Theme.hairline)
                ClaimRowBar(
                    kind: .session,
                    itemId: session.id,
                    itemTitle: InboxLabel.primary(session),
                    onOpenDetail: openClaim
                )
            }
        }
        .padding(Theme.Spacing.lg)
        .frame(maxWidth: .infinity, alignment: .leading)
        .styrmanCard(accentBar: permission != nil ? Theme.attention : (session.status == .error ? Theme.error : nil),
                     codeTitle: InboxLabel.primary(session))
        .onChange(of: session.updatedMs) { _, _ in
            if sent { sent = false }
        }
        .onChange(of: sent) { _, now in
            if now { answered?() }
        }
    }

    private func header(tint: Color) -> some View {
        let stacked = dynamicTypeSize.isAccessibilitySize
        let layout = stacked
            ? AnyLayout(VStackLayout(alignment: .leading, spacing: Theme.Spacing.sm))
            : AnyLayout(HStackLayout(alignment: .center, spacing: Theme.Spacing.md))

        return layout {
            Button(action: open) {
                HStack(alignment: .center, spacing: Theme.Spacing.md) {
                    AgentSquareAvatar(agent: session.agent, size: 40, radius: 11)

                    VStack(alignment: .leading, spacing: 2) {
                        HStack(spacing: 4) {
                            if !Theme.selected.isCode {
                                Text(InboxLabel.primary(session))
                                    .font(Theme.font(.rowTitle, classic: .headline.weight(.semibold)))
                                    .systemLabel()
                                    .foregroundStyle(Theme.textPrimary)
                                    .lineLimit(1)
                            }
                            if session.editOverlap { EditOverlapBadge() }
                            Image(systemName: "chevron.right")
                                .font(.caption2.weight(.semibold))
                                .foregroundStyle(Theme.textSecondary.opacity(0.6))
                        }

                        HStack(spacing: 4) {
                            Text(InboxLabel.secondary(session, machine: machine))
                                .accessibilityLabel(InboxLabel.primary(session) + " · " + InboxLabel.secondary(session, machine: machine),
                                                    isEnabled: Theme.selected.isCode)
                                .lineLimit(1)
                                .truncationMode(.tail)
                            Text("·")
                            Text(updatedDate, format: .relative(presentation: .named))
                                .lineLimit(1)
                                .layoutPriority(1)
                        }
                        .font(.caption)
                        .foregroundStyle(Theme.textSecondary)
                    }

                    Spacer(minLength: 0)
                }
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .accessibilityHint("Opens this session")

            Button(action: markDone) { Text("Done").systemLabel() }
                .buttonStyle(StyrmanSecondaryButtonStyle(fullWidth: stacked))
                .fixedSize(horizontal: !stacked, vertical: false)
                .help("Hide this answer until the session replies or asks again")
        }
    }

    @ViewBuilder
    private var answerBody: some View {
        if let text = latestAnswer, !text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            let parsed = NextSteps.split(text)
            let bodyText = (!parsed.steps.isEmpty && !parsed.body.isEmpty) ? parsed.body : text
            let needsMore = bodyText.count > 320 || bodyText.components(separatedBy: .newlines).count > 7
            let showSteps = !parsed.steps.isEmpty
                && session.acceptsPrompts
                && session.status != .working
                && pickedStepsFor != text
                && !sent
            // Only a Next list: the buttons say it; the list returns as text once they're gone.
            let shown = NextSteps.shownText(raw: text, buttonsShown: showSteps, chosen: chosenStep)
            VStack(alignment: .leading, spacing: 8) {
                if let shown {
                    ReplyText(raw: shown, selectable: true)
                        .lineLimit(expanded ? nil : 8)
                        .frame(maxHeight: expanded ? nil : 210, alignment: .top)
                        .clipped()
                }
                if needsMore {
                    Button(expanded ? "Less" : "More") {
                        withAnimation(.snappy(duration: 0.2)) { expanded.toggle() }
                    }
                    .font(.footnote.weight(.medium))
                    .foregroundStyle(Theme.textSecondary)
                    .buttonStyle(.plain)
                }
                if let checks = inboxChecks {
                    ChecksRow(brief: checks, sessionId: session.id, showGroupHint: false)
                }
                if showSteps {
                    NextStepsBar(steps: parsed.steps, agent: session.agent) { step in
                        if connection.sendPrompt(session: session.id, text: step) {
                            withAnimation(.snappy(duration: 0.2)) {
                                pickedStepsFor = text
                                chosenStep = step
                                sent = true
                            }
                        }
                    }
                    .padding(.top, 2)
                    .transition(.opacity)
                }
            }
        } else {
            let fallback = session.activity?.trimmingCharacters(in: .whitespacesAndNewlines)
            Text((fallback?.isEmpty == false ? fallback! : "Waiting for you"))
                .font(.callout)
                .foregroundStyle(Theme.textSecondary)
        }
    }

    private var replyBar: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack(spacing: 8) {
                QuickPromptButton(disabled: !session.acceptsPrompts) { prompt in
                    if connection.sendPrompt(session: session.id, text: prompt) {
                        withAnimation(.snappy(duration: 0.2)) { sent = true }
                    }
                }
                if sent {
                    Label("Sent", systemImage: "checkmark.circle.fill")
                        .font(.footnote.weight(.medium))
                        .foregroundStyle(Theme.live)
                        .transition(.opacity)
                }
            }
            HStack(alignment: .bottom, spacing: 8) {
                MessageField(placeholder: "Reply to \(session.agent.displayName)…", text: $reply,
                             lines: 1...5, style: .callout, onReturn: send, codePrompt: true)
                    .padding(.horizontal, Theme.Spacing.md)
                    .padding(.vertical, 10)
                    .frame(minHeight: 44)
                    .background(Theme.bubble, in: RoundedRectangle(cornerRadius: Theme.Radius.composer, style: .continuous))
                    .codeOutline()
                    .onChange(of: reply) { _, new in
                        if !new.isEmpty, sent { sent = false }
                    }
                Button(action: send) {
                    Image(systemName: "arrow.up")
                        .font(.subheadline.weight(.semibold))
                        .foregroundStyle(canSend ? Theme.onSolid : Theme.textSecondary)
                        .frame(width: 34, height: 34)
                        .background(canSend ? Theme.solid : Theme.bubble, in: Circle())
                        .frame(width: 44, height: 44)
                        .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .disabled(!canSend)
                .accessibilityLabel("Send reply")
            }
        }
    }
}

/// A saved view of the Inbox: its session cards only, in an order that holds while you
/// look (new cards wait behind a chip), with Next after you answer one. It reads no decks,
/// tasks or jobs, and is only built while a view is selected.
private struct SavedViewList: View {
    @Environment(Machines.self) private var machines
    let view: SavedInboxView
    @Binding var cleared: InboxCleared
    @Binding var doneUndo: DoneUndo?
    @Binding var claimFilter: InboxClaimFilter
    @Binding var activeClaimTarget: ClaimTarget?
    let open: (String) -> Void

    @State private var stableOrder = InboxStableOrder()
    @State private var pending: PendingNext?

    /// An answered card whose successor we move to once it leaves the list.
    private struct PendingNext {
        let answered: String
        /// The shown order when it was answered.
        let order: [String]
        let at: Date
        var expired: Bool { Date().timeIntervalSince(at) > 15 }
    }

    private func merge(_ ids: [String], _ scope: String) {
        withAnimation(Theme.Motion.snappy) { stableOrder.merge(current: ids, scope: scope) }
    }

    private func refresh(_ ids: [String], _ scope: String) async {
        merge(ids, scope)
        await machines.refreshDecks()
    }

    var body: some View {
        let projection = InboxProjection(sessionsOf: machines, cleared: cleared, claimFilter: claimFilter)
        let matching = view.apply(projection.items, permissions: projection.openPermissions) { session in
            machines.connection(for: session.id).inboxMachineId
        }
        let currentIds = matching.map(\.id)
        // Editing the view or changing the filter starts from what it now matches.
        let scope = "\(view.fingerprint)|\(claimFilter.rawValue)"
        let layout = stableOrder.layout(current: currentIds, scope: scope)
        let byId = Dictionary(matching.map { ($0.id, $0) }, uniquingKeysWith: { first, _ in first })
        let items = layout.ids.compactMap { byId[$0] }
        let ids = layout.ids

        ScrollViewReader { proxy in
            ScrollView {
                LazyVStack(spacing: Theme.Spacing.md) {
                    InboxWalkRow()
                    if projection.anyTeamMode {
                        Picker("Filter", selection: $claimFilter) {
                            ForEach(InboxClaimFilter.allCases) { mode in
                                Text(mode.rawValue).tag(mode)
                            }
                        }
                        .pickerStyle(.segmented)
                    }
                    if items.isEmpty {
                        ContentUnavailableView(
                            "Nothing in “\(view.name)”",
                            systemImage: "tray",
                            description: Text("Choose All to see everything that needs you.")
                        )
                        .padding(.top, 48)
                    }
                    ForEach(items) { session in
                        card(session, ids: ids, permission: projection.openPermissions[session.id], proxy: proxy)
                    }
                }
                .padding(.horizontal, Theme.Spacing.lg)
                .padding(.vertical, Theme.Spacing.md)
                .frame(maxWidth: 720)
                .frame(maxWidth: .infinity)
            }
            .refreshable { await refresh(currentIds, scope) }
            .overlay(alignment: .top) {
                if layout.newCount > 0 {
                    InboxNewChip(count: layout.newCount) { merge(currentIds, scope) }
                }
            }
            .onAppear { merge(currentIds, scope) }
            .onDisappear { pending = nil }
            .onChange(of: scope) { _, new in
                pending = nil
                stableOrder.merge(current: currentIds, scope: new)
            }
            .onChange(of: currentIds) { _, now in
                var next = stableOrder
                next.reconcile(current: now, scope: scope)
                if next != stableOrder { stableOrder = next }
            }
            .onChange(of: ids) { _, now in
                // The answered card left: go on to the first card after it that is still here.
                guard let waiting = pending else { return }
                if waiting.expired { pending = nil; return }
                guard !now.contains(waiting.answered) else { return }
                pending = nil
                if let target = InboxNext.after(waiting.answered, in: waiting.order, live: now) {
                    withAnimation(Theme.Motion.snappy) { proxy.scrollTo(target, anchor: .top) }
                }
            }
        }
    }

    private func card(_ session: SessionSummary, ids: [String], permission: PermissionItem?,
                      proxy: ScrollViewProxy) -> some View {
        let connection = machines.connection(for: session.id)
        let machineName = machines.several && !connection.host.isEmpty ? connection.host : nil
        var next: (() -> Void)?
        if let following = InboxNext.after(session.id, in: ids) {
            next = {
                pending = nil
                withAnimation(Theme.Motion.snappy) { proxy.scrollTo(following, anchor: .top) }
            }
        }
        return InboxCard(
            session: session,
            permission: permission,
            machine: machineName,
            checksGrouped: false,
            open: { pending = nil; open(session.id) },
            openWaitingSession: { id in pending = nil; open(id) },
            markDone: {
                withAnimation(Theme.Motion.snappy) {
                    InboxDone.mark(session, cleared: &cleared, undo: &doneUndo, machines: machines)
                }
            },
            openClaim: {
                activeClaimTarget = ClaimTarget(
                    kind: .session,
                    itemId: session.id,
                    title: InboxLabel.primary(session),
                    connection: connection
                )
            },
            next: next,
            answered: { pending = PendingNext(answered: session.id, order: ids, at: Date()) }
        )
        .environment(connection)
    }
}

/// Owner approval card for a pending Team administration request in the Inbox.
private struct AdminApprovalCard: View {
    @Environment(DaemonConnection.self) private var connection
    let request: AdminRequest
    let machine: String?
    let openClaim: () -> Void
    @State private var busy = false
    @State private var error: String?

    var body: some View {
        VStack(alignment: .leading, spacing: Theme.Spacing.md) {
            HStack(alignment: .center, spacing: Theme.Spacing.md) {
                Image(systemName: "person.badge.shield.checkmark.fill")
                    .font(.headline.weight(.semibold))
                    .foregroundStyle(Theme.attention)
                    .frame(width: 40, height: 40)
                    .background(Theme.attention.opacity(0.14), in: RoundedRectangle(cornerRadius: 11, style: .continuous))

                VStack(alignment: .leading, spacing: 2) {
                    if !Theme.selected.isCode {
                        Text("Team administration")
                            .font(.headline.weight(.semibold))
                            .foregroundStyle(Theme.textPrimary)
                            .lineLimit(1)
                    }
                    HStack(spacing: 4) {
                        Text(subtitle)
                            .lineLimit(1)
                            .truncationMode(.tail)
                        Text("·")
                        Text(request.createdAt, format: .relative(presentation: .named))
                            .lineLimit(1)
                            .layoutPriority(1)
                    }
                    .font(.caption)
                    .foregroundStyle(Theme.textSecondary)
                }
                Spacer(minLength: 0)
            }

            Divider().overlay(Theme.hairline)

            VStack(alignment: .leading, spacing: 4) {
                Text(request.change.summary)
                    .font(.callout.weight(.semibold))
                    .foregroundStyle(Theme.textPrimary)
                    .fixedSize(horizontal: false, vertical: true)
                if let detail = request.change.detail {
                    Text(detail)
                        .font(.footnote)
                        .foregroundStyle(Theme.textSecondary)
                }
            }

            if let error {
                Text(error)
                    .font(.footnote)
                    .foregroundStyle(Theme.error)
                    .fixedSize(horizontal: false, vertical: true)
            }

            VStack(spacing: Theme.Spacing.sm) {
                Button {
                    Task { await decide(.approve) }
                } label: {
                    if busy {
                        ProgressView().tint(Theme.onSolid)
                    } else {
                        Label("Approve", systemImage: "checkmark")
                    }
                }
                .buttonStyle(StyrmanPrimaryButtonStyle(fullWidth: true))
                .disabled(busy)

                Button {
                    Task { await decide(.deny) }
                } label: {
                    Label("Deny", systemImage: "xmark")
                }
                .buttonStyle(StyrmanDestructiveButtonStyle(fullWidth: true))
                .disabled(busy)
            }

            if connection.teamModeSupported {
                Divider().overlay(Theme.hairline)
                ClaimRowBar(
                    kind: .adminRequest,
                    itemId: request.id,
                    itemTitle: request.change.summary,
                    onOpenDetail: openClaim
                )
            }
        }
        .padding(Theme.Spacing.lg)
        .frame(maxWidth: .infinity, alignment: .leading)
        .styrmanCard(accentBar: Theme.attention, codeTitle: "Team administration")
    }

    private var subtitle: String {
        var parts = ["\(request.requestedBy) (\(request.requestedDevice))"]
        if let machine, !machine.isEmpty { parts.append(machine) }
        return parts.joined(separator: " · ")
    }

    private func decide(_ decision: AdminDecision) async {
        busy = true
        error = nil
        defer { busy = false }
        do {
            _ = try await connection.decideAdminRequest(request.id, decision: decision)
        } catch {
            self.error = error.localizedDescription
        }
    }
}

/// One row in the "While you were away" section: session label, activity summary,
/// and the first lines of its latest answer. Tap opens the session.
private struct DigestRow: View {
    let item: DigestItem
    let session: SessionSummary?
    let machine: String?
    let open: () -> Void

    private var primaryLabel: String {
        if let session { return InboxLabel.primary(session) }
        return item.session
    }

    private var secondaryLabel: String? {
        if let session { return InboxLabel.secondary(session, machine: machine) }
        if let m = machine?.trimmingCharacters(in: .whitespacesAndNewlines), !m.isEmpty {
            return m
        }
        return nil
    }

    private var summary: String {
        item.summaryLine
    }

    private var answerPreview: String? {
        guard let raw = item.lastAnswer?.trimmingCharacters(in: .whitespacesAndNewlines),
              !raw.isEmpty else { return nil }
        let parsed = NextSteps.split(raw)
        let text = (!parsed.steps.isEmpty && !parsed.body.isEmpty) ? parsed.body : raw
        return text.trimmingCharacters(in: .whitespacesAndNewlines)
    }

    var body: some View {
        Button(action: open) {
            HStack(alignment: .top, spacing: Theme.Spacing.md) {
                if let session {
                    AgentSquareAvatar(agent: session.agent, size: 32, radius: 9)
                }
                VStack(alignment: .leading, spacing: 5) {
                    HStack(spacing: Theme.Spacing.sm) {
                        Text(primaryLabel)
                            .font(.headline.weight(.semibold))
                            .foregroundStyle(Theme.textPrimary)
                            .lineLimit(1)
                        Spacer(minLength: Theme.Spacing.sm)
                        Image(systemName: "chevron.right")
                            .font(.caption2.weight(.semibold))
                            .foregroundStyle(Theme.textSecondary.opacity(0.6))
                    }

                    HStack(spacing: 4) {
                        if let secondary = secondaryLabel {
                            Text(secondary)
                                .lineLimit(1)
                                .truncationMode(.tail)
                            Text("·")
                        }
                        Text(Date(timeIntervalSince1970: Double(item.lastMs) / 1000),
                             format: .relative(presentation: .named))
                            .lineLimit(1)
                            .layoutPriority(1)
                    }
                    .font(.caption)
                    .foregroundStyle(Theme.textSecondary)

                    if !summary.isEmpty {
                        Text(summary)
                            .font(.caption)
                            .foregroundStyle(Theme.textSecondary)
                            .lineLimit(1)
                    }
                    if let answer = answerPreview, !answer.isEmpty {
                        Text(ReplyText.inline(answer)) // `code` and **bold**, not raw marks
                            .font(.callout)
                            .foregroundStyle(Theme.textPrimary)
                            .lineLimit(3)
                            .multilineTextAlignment(.leading)
                    }
                }
            }
            .padding(Theme.Spacing.lg)
            .frame(maxWidth: .infinity, alignment: .leading)
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
    }
}
