// The machines this phone is paired with (your Mac, a remote one…): one connection
// each, all of them live while the app is open. The list shows every machine's
// sessions together, and each session talks to its own machine.

import Foundation
#if os(iOS)
import Network
#endif
import Observation

extension SessionSummary {
    var isStoppable: Bool {
        shared && hasLiveControls && (status == .working || status == .needsApproval)
    }
}

@MainActor
@Observable
final class Machines {
    /// Paired machines, in the order they were paired.
    private(set) var all: [DaemonConnection]
    /// The machine things without one of their own go to (new sessions start here
    /// first, usage, the Live Activity): the last one chosen. Before any pairing, a
    /// connection about to be paired.
    private(set) var current: DaemonConnection
    /// "Add a machine" is open (the pairing screen, in a sheet).
    var adding = false
    /// A session to open on top of everything (a notification, a link, one just started).
    var requestedSession: String?
    /// A session to open on top of the one shown (a helper's chat).
    var pushedSession: String?
    /// Open the Inbox (e.g. from tapping an ADMIN push notification).
    var requestedInbox = false
    /// Open the morning brief (from tapping its daily push).
    var requestedMorningBrief = false
    var requestedUsage = false
    /// Open a card deck straight away (e.g. from tapping a DECK push notification).
    struct RequestedDeck: Identifiable, Equatable, Sendable {
        let id: String
        let machine: String?
    }
    var requestedDeck: RequestedDeck?

    /// A `styrman://form/…` or `styrman://new…` link from another app, waiting for the
    /// session list to show its prefilled screen (nothing starts by itself).
    struct RequestedAppLink: Identifiable, Equatable {
        let id = UUID()
        let result: Result<AppLink, AppLinkError>
    }
    var requestedAppLink: RequestedAppLink?

    struct RequestedTask: Equatable, Sendable {
        let id: String
        let machine: String?
        /// When the push was tapped; an unresolved request is dropped a minute later.
        let tappedAt: Date = Date()
        /// The "Claim" button was used: claim the task once it is found, then show it.
        let claim: Bool

        /// `action` is the notification action identifier: "TASK_CLAIM" claims,
        /// anything else ("TASK_OPEN", a tap on the body) just opens.
        init?(category: String, payload: [AnyHashable: Any], action: String? = nil) {
            let task = payload["task"] as? String
            self.claim = action == "TASK_CLAIM"
            guard category == "TASK" || category == "TASK_DUE" || (task != nil && category != "DECK"),
                  let id = (task?.isEmpty == false ? task : nil) ?? (payload["request"] as? String),
                  !id.isEmpty else { return nil }
            self.id = id
            let machine = payload["machine"] as? String
            self.machine = machine?.isEmpty == false ? machine : nil
        }
    }
    var requestedTask: RequestedTask?

    struct RequestedJob: Identifiable, Equatable, Sendable {
        let id: String
        let machine: String?

        init?(request: String?, machine: String?) {
            guard let request, request.hasPrefix("job-"), request.count > 4 else { return nil }
            id = String(request.dropFirst(4))
            self.machine = machine
        }
    }
    var requestedJob: RequestedJob?

    func connection(forJob request: RequestedJob) -> DaemonConnection? {
        all.first { $0.credentials?.deviceId == request.machine && request.machine != nil }
            ?? all.first { $0.jobs?.runs.contains(where: { $0.id == request.id }) == true }
            ?? (all.count == 1 ? all.first : nil)
    }

    var catchUpInbox: [(key: ObjectIdentifier, summary: CatchUpSummary, connection: DaemonConnection)] {
        all.compactMap { connection in
            guard connection.state == .connected, connection.sessionsLoaded,
                  let summary = connection.catchUp else { return nil }
            return (ObjectIdentifier(connection), summary, connection)
        }
        .sorted { $0.summary.untilMs > $1.summary.untilMs }
    }

    var branchInbox: [(key: String, branch: SessionBranch, connection: DaemonConnection)] {
        all.filter { $0.state == .connected }.flatMap { connection in
            connection.sessionBranches.filter(\.ready).map { branch in
                ("\(ObjectIdentifier(connection))-\(branch.session)", branch, connection)
            }
        }
    }

    var jobInbox: [(key: String, run: JobRun, connection: DaemonConnection)] {
        all.filter { $0.state == .connected }
            .flatMap { connection in
                (connection.jobs?.runs ?? []).filter(\.needsYou).map { run in
                    ("\(ObjectIdentifier(connection))-\(run.id)", run, connection)
                }
            }
            .sorted { ($0.run.finishedMs ?? $0.run.startedMs) > ($1.run.finishedMs ?? $1.run.startedMs) }
    }
    /// Jobs files waiting to be accepted, on every connected Mac (Inbox items).
    var jobFileInbox: [(key: String, pending: JobsFilePending, connection: DaemonConnection)] {
        all.filter { $0.state == .connected }
            .flatMap { connection in
                (connection.jobs?.pending ?? []).map { pending in
                    ("\(ObjectIdentifier(connection))-file-\(pending.repo)", pending, connection)
                }
            }
    }
    /// Work ready to ship, on every connected Mac (Inbox items).
    var shipInbox: [(key: String, card: ShipRepo, connection: DaemonConnection)] {
        all.filter { $0.state == .connected }
            .flatMap { connection in
                connection.ship.repos.map { card in
                    ("\(ObjectIdentifier(connection))-ship-\(card.repo)", card, connection)
                }
            }
    }
    /// The session currently open in the Mac window's detail column (used by menu bar commands).
    var activeSessionId: String?
    @ObservationIgnored var foregroundConversations: [UUID: (session: String, machine: String?)] = [:]

    func showsForegroundConversation(_ session: String, machine: String?) -> Bool {
        foregroundConversations.values.contains {
            $0.session == session && (machine == nil || $0.machine == machine)
        }
    }

    /// Menu-bar command for the session list and detail pane on the Mac (bumping `id` so repeats fire).
    enum MacCommand: Equatable, Sendable {
        case newSession
        case openTerminal
        case toggleTerminal
        case globalTerminal
        case open(Int)
        /// The session above (-1) or below (+1) the open one in the list.
        case step(Int)
        case refresh
        case toggleSidebar
        case showJobs
        case showWorkload(String)
        case showInbox
        case showUsage
        case approveOpen
        case denyOpen
        case stopActive
        case renameActive
        case stopSharingActive
        case openFamily(Int)
    }
    var macCommand: (id: Int, command: MacCommand)?
    @ObservationIgnored private var macCommandSeq = 0

    func perform(_ command: MacCommand) {
        macCommandSeq &+= 1
        macCommand = (macCommandSeq, command)
    }
    func workloadDestination(_ deviceId: String) -> WorkloadDestination? {
        all.first { $0.credentials?.deviceId == deviceId && $0.workloadSupported }
            .map { WorkloadDestination(connection: $0) }
    }

    /// Folder paths belong to the daemon, not the client filesystem.
    var shortcutConnection: DaemonConnection {
        activeSessionId.map { connection(for: $0) } ?? lastTerminalConnection
    }

    var lastTerminalConnection: DaemonConnection {
        let id = TerminalShortcut.defaults.string(forKey: "terminal.lastMachine")
        return all.first { $0.credentials?.deviceId == id && id != nil } ?? current
    }

    var shortcutFolder: String {
        let conn = shortcutConnection
        return TerminalShortcut.folder(session: activeSessionId.flatMap { conn.session($0)?.cwd },
                                       last: conn.lastTerminalFolder, home: conn.folders?.home)
    }

    /// Whether connections are enabled, including during iOS background grace.
    @ObservationIgnored private var active = false
    #if os(iOS)
    @ObservationIgnored private var foreground = false
    @ObservationIgnored private var pathMonitor: NWPathMonitor?
    @ObservationIgnored private var lastPath: NWPath?
    #endif
    /// Sessions whose machine is known before its list arrives (opened from a
    /// notification as the app starts).
    @ObservationIgnored private var owners: [String: DaemonConnection] = [:]

    /// APNs token (hex): every machine gets it, so each can notify.
    @ObservationIgnored var pushToken: String? {
        didSet { all.forEach { $0.pushToken = pushToken } }
    }

    init() {
        let paired = CredentialStore.loadAll()
        let all = paired.machines.map { DaemonConnection(credentials: $0) }
        self.all = all
        current = all.first { $0.credentials?.deviceId == paired.current } ?? all.first ?? DaemonConnection(credentials: nil)
        for c in all { c.machines = self }
        current.machines = self
        regroup()
    }

    /// Offline machine set for previews and snapshot tests (no Keychain I/O).
    init(offline connections: [DaemonConnection]) {
        self.all = connections
        self.current = connections.first ?? DaemonConnection(credentials: nil)
        for c in connections { c.machines = self }
        current.machines = self
        regroup()
        // A local (demo) machine has its list before it knows these machines.
        workOverviewChanged()
    }
    #if DEBUG
    convenience init(fixture connections: [DaemonConnection]) { self.init(offline: connections) }
    #endif

    var isDemo: Bool { current.isDemo }
    var paired: Bool { current.credentials != nil }
    /// More than one machine: sessions say which they're on.
    var several: Bool { all.count > 1 }

    struct StopTarget {
        let connection: DaemonConnection
        let sessionID: String
        let name: String
    }

    private(set) var stopAllConfirmation: [StopTarget]?

    var stoppableCount: Int {
        guard !isDemo else { return 0 }
        return all.reduce(0) { count, connection in
            guard connection.state == .connected else { return count }
            return count + connection.stoppableSessionCount
        }
    }

    private func stoppableTargets() -> [StopTarget] {
        all.filter { $0.state == .connected }.flatMap { connection in
            var seen: Set<String> = []
            return connection.sessions.compactMap { session -> StopTarget? in
                guard seen.insert(session.id).inserted, session.isStoppable else { return nil }
                let name = session.name.map { "\(session.repoName) / \($0)" } ?? session.repoName
                return StopTarget(connection: connection, sessionID: session.id, name: name)
            }
        }
    }

    func requestStopAll() {
        guard !isDemo, stopAllConfirmation == nil else { return }
        // Empty: the dialog says nothing is running (the More menu always offers it).
        stopAllConfirmation = stoppableTargets()
    }

    func dismissStopAll() {
        stopAllConfirmation = nil
    }

    /// Returns the number of interrupt requests issued. A confirmation only covers
    /// its original sessions, and those must still be stoppable when it is accepted.
    func stopAll(confirmed: [StopTarget]? = nil) -> Int {
        guard !isDemo else { return 0 }
        var count = 0
        for target in confirmed ?? stoppableTargets() {
            let connection = target.connection
            guard all.contains(where: { $0 === connection }), connection.state == .connected,
                  let session = connection.session(target.sessionID), session.isStoppable else { continue }
            connection.interrupt(session.id)
            count += 1
        }
        return count
    }

    /// Every machine's sessions, where something happened last first.
    private(set) var sessions: [SessionSummary] = []
    /// The same, by section.
    private(set) var grouped = Grouped()

    struct Grouped: Equatable {
        var working: [SessionSummary] = []
        var needsYou: [SessionSummary] = []
        var done: [SessionSummary] = []
    }

    private(set) var activeSessions: [SessionSummary] = []
    /// The pinned Lead row and the repo filter's lookup: worked out here, once per change
    /// to the session list, so list bodies only read it (`.none` without a live lead).
    private(set) var leadIndex = LeadIndex.none
    /// The Work row and list across machines (`.none` until a Mac sends one).
    private(set) var workIndex = WorkIndex.none
    private(set) var activePreloadIDs: [String] = []

    /// Bumped when a session joins, leaves or changes section: the list animates
    /// those moves, not every status or activity change.
    private(set) var layout = 0
    /// Which machine each listed session is on.
    @ObservationIgnored private var ownerOf: [String: DaemonConnection] = [:]
    @ObservationIgnored private var sectionOf: [String: SessionSection] = [:]
    @ObservationIgnored private var duplicateSessionIDs = false
    @ObservationIgnored private var pendingRegroup: Task<Void, Never>?
    @ObservationIgnored private var changedConnections: [ObjectIdentifier: DaemonConnection] = [:]
    @ObservationIgnored private var needsReorder = false
    private static let regroupWindow: Duration = .milliseconds(125)
    /// Active sessions the list asked to keep preloaded (paired with a few newest Done ones).
    @ObservationIgnored private var activePreload: [String] = []
    private static let donePreloadLimit = 6
    @ObservationIgnored private var pulsedWaitingRequests: Set<String> = []

    /// Only one reminder animation across the app's presentation surfaces.
    func markWaitingReminderPulsed(_ id: String) -> Bool {
        pulsedWaitingRequests.insert(id).inserted
    }

    /// Gather ordinary deltas across machines in one window. Structural changes
    /// flush that window immediately, including any summaries already waiting.
    func sessionsChanged(on connection: DaemonConnection? = nil, immediately: Bool, reorder: Bool = true) {
        if let connection { changedConnections[ObjectIdentifier(connection)] = connection }
        needsReorder = needsReorder || reorder
        if immediately {
            pendingRegroup?.cancel()
            publishSessions()
        } else if pendingRegroup == nil {
            pendingRegroup = Task { @MainActor [weak self] in
                try? await Task.sleep(for: Self.regroupWindow)
                guard !Task.isCancelled else { return }
                self?.publishSessions()
            }
        }
    }

    private func publishSessions() {
        pendingRegroup = nil
        let changed = changedConnections
        changedConnections.removeAll()
        let reorder = needsReorder
        needsReorder = false
        for connection in changed.values { connection.publishSessionChanges() }
        regroup(reorder: reorder)
    }

    private func regroup(reorder: Bool = true) {
        let merged: [SessionSummary]
        let updateLayout = reorder || duplicateSessionIDs
        if updateLayout {
            var owners: [String: DaemonConnection] = [:]
            let rows = all.flatMap { connection in
                let rows = connection.sessions
                for s in rows where owners[s.id] == nil { owners[s.id] = connection }
                return rows
            }
            ownerOf = owners
            let families = SessionFamilies(rows)
            merged = families.byActivity(rows)
            duplicateSessionIDs = families.count != rows.count
            // A duplicate ID can have a different first occurrence after sorting.
            sectionOf = duplicateSessionIDs ? SessionFamilies(merged).sections(merged) : families.sections(merged)
        } else {
            merged = sessions.map { ownerOf[$0.id]?.session($0.id) ?? $0 }
        }
        var g = Grouped()
        var active: [SessionSummary] = []
        for s in merged {
            switch sectionOf[s.id] ?? .done {
            case .working:
                g.working.append(s)
                active.append(s)
            case .needsYou:
                g.needsYou.append(s)
                active.append(s)
            case .done: g.done.append(s)
            }
        }
        if merged != sessions {
            sessions = merged
            let index = LeadIndex.hasLead(in: merged)
                ? LeadIndex.build(from: merged, extraRoots: all.flatMap { $0.projects.map(\.root) })
                : LeadIndex.none
            if index != leadIndex { leadIndex = index }
        }
        if active != activeSessions { activeSessions = active }
        if updateLayout {
            let ids = { (g: Grouped) in [g.working.map(\.id), g.needsYou.map(\.id), g.done.map(\.id)] }
            if ids(g) != ids(grouped) { layout &+= 1 }
            let running = g.working + g.needsYou
            let approvals = running.lazy.filter { $0.status == .needsApproval }
            let others = running.lazy.filter { $0.status != .needsApproval }
            let preload = (Array(approvals.prefix(8)) + Array(others.prefix(8))).prefix(8).map(\.id)
            if preload != activePreloadIDs { activePreloadIDs = preload }
        }
        if g != grouped { grouped = g }
        if updateLayout { syncPreload() }
    }

    /// A machine's Work list changed (or one joined or left).
    func workOverviewChanged() {
        let index = WorkIndex.build(all.compactMap { c in
            guard let overview = c.workOverview else { return nil }
            return (machine: Self.workKey(c), host: c.host, overview: overview)
        })
        if index != workIndex { workIndex = index }
    }

    /// The machine a Work list row is on (`WorkIndex.Row.machine`).
    func machine(_ key: String) -> DaemonConnection? {
        all.first { Self.workKey($0) == key }
    }

    /// Its device id; the demo's machine has none.
    private static func workKey(_ c: DaemonConnection) -> String { c.credentials?.deviceId ?? "local" }

    /// The machine a session is on.
    func connection(for session: String) -> DaemonConnection {
        if let c = owners[session] ?? ownerOf[session] { return c }
        return all.first { $0.session(session) != nil } ?? all.first { $0.knows(session) } ?? current
    }

    /// Its name, when there's more than one to tell apart.
    func machineName(of session: String) -> String? {
        several ? connection(for: session).host : nil
    }

    /// The machine new things go to by default.
    func select(_ c: DaemonConnection) {
        guard c !== current, all.contains(where: { $0 === c }) else { return }
        current = c
        if let id = c.credentials?.deviceId { try? CredentialStore.change { $0.current = id } }
    }

    /// Pair with a machine: the first, or one more (a Mac already paired is paired
    /// again, in place of the old pairing).
    func pair(with link: PairingLink, deviceName: String, proof: SignInProof? = nil) async throws {
        let c = paired ? blank() : current
        try await c.pair(with: link, deviceName: deviceName, proof: proof)
    }

    private func blank() -> DaemonConnection {
        let c = DaemonConnection(credentials: nil)
        c.machines = self
        c.pushToken = pushToken
        return c
    }

    /// A connection was just paired: it joins, replacing an earlier pairing with
    /// the same Mac.
    func adopt(_ c: DaemonConnection) {
        guard let creds = c.credentials else { return }
        let replaced = all.filter { $0 !== c && ($0.credentials?.deviceId == creds.deviceId || $0.credentials?.wsURL == creds.wsURL) }
        replaced.forEach { $0.disconnect() }
        owners = owners.filter { o in !replaced.contains { $0 === o.value } }
        all.removeAll { r in replaced.contains { $0 === r } }
        if !all.contains(where: { $0 === c }) { all.append(c) }
        c.pushToken = pushToken
        #if os(iOS)
        if foreground { c.appResumed() }
        #endif
        if current.credentials == nil || replaced.contains(where: { $0 === current }) { current = c }
        adding = false
        sessionsChanged(immediately: true)
        workOverviewChanged()
    }

    /// Grants asked for and not yet seen to have arrived ("watched>watcher").
    @ObservationIgnored private var macLinksAsked: Set<String> = []

    /// Paired Macs watch each other, so one can say when another stops answering.
    /// They have no link of their own: this device, paired with both, introduces them.
    func linkMacs() {
        for watcher in all {
            guard watcher.state == .connected, let by = watcher.macWatch, by.canPush else { continue }
            for other in all where other !== watcher {
                guard other.state == .connected, let of = other.macWatch, of.id != by.id,
                      !of.watchers.contains(by.id) || !by.watches.contains(of.id),
                      macLinksAsked.insert("\(of.id)>\(by.id)").inserted else { continue }
                watcher.createMacWatch(id: of.id, host: other.host)
            }
        }
    }

    func deliver(_ grant: MacWatchGrant) {
        all.first { $0.macWatch?.id == grant.watched }?.addMacWatcher(grant)
    }

    /// A Mac connected again: what it says now is what counts.
    func forgetMacLinkRequests(_ c: DaemonConnection) {
        guard let id = c.macWatch?.id else { return }
        macLinksAsked = macLinksAsked.filter { !$0.split(separator: ">").contains(Substring(id)) }
    }

    /// Before a machine is forgotten: it and the others stop watching each other.
    func unlinkMacs(_ c: DaemonConnection) {
        guard let gone = c.macWatch?.id else { return }
        forgetMacLinkRequests(c)
        for other in all where other !== c {
            guard let id = other.macWatch?.id, id != gone else { continue }
            other.forgetMacWatch(id: gone)
            c.forgetMacWatch(id: id)
        }
    }

    /// A machine was forgotten.
    func drop(_ c: DaemonConnection) {
        all.removeAll { $0 === c }
        owners = owners.filter { $0.value !== c }
        sessionsChanged(immediately: true)
        workOverviewChanged()
        guard current === c else { return }
        if let next = all.first {
            current = next
            if let id = next.credentials?.deviceId { try? CredentialStore.change { $0.current = id } }
        } else {
            current = blank()
        }
    }

    /// Open a session (from a notification, a link…) on its machine: the one named,
    /// the one that has it, or (asked) the one that knows it.
    func open(session: String, machine: String? = nil) {
        if let machine, let c = all.first(where: { $0.credentials?.deviceId == machine }) {
            return request(session, on: c)
        }
        if !several || all.contains(where: { $0.knows(session) }) {
            requestedSession = session
            return
        }
        Task {
            let found = await CredentialStore.machine(for: session)
            if let c = all.first(where: { $0.credentials?.deviceId == found?.deviceId }) { owners[session] = c }
            requestedSession = session
        }
    }

    /// Open a card deck (from a DECK notification or row tap).
    func open(deck id: String, machine: String? = nil) {
        requestedDeck = RequestedDeck(id: id, machine: machine)
    }

    /// Connection owning `deckId` (matching `machine` if given, else any machine that has it, else `current`).
    func connection(forDeck deckId: String, machine: String? = nil) -> DaemonConnection {
        if let machine, let c = all.first(where: { $0.credentials?.deviceId == machine }) {
            return c
        }
        if let c = all.first(where: { $0.decks.contains(where: { $0.id == deckId }) }) {
            return c
        }
        return current
    }

    func connections(forTask request: RequestedTask) -> [DaemonConnection] {
        if let machine = request.machine {
            return all.filter { $0.credentials?.deviceId == machine }
        }
        // APNs can omit the machine. The task id can be looked up on each paired Mac.
        return all
    }

    /// All open card decks across connected machines, newest first.
    var openDecks: [(deck: DeckSummary, connection: DaemonConnection)] {
        all.filter { $0.state == .connected }
            .flatMap { c in c.openDecks.map { (deck: $0, connection: c) } }
            .sorted { $0.deck.createdMs > $1.deck.createdMs }
    }

    /// Decks finished in the last three days, newest first: reopened from the Inbox
    /// to change an answer.
    var recentDoneDecks: [(deck: DeckSummary, connection: DaemonConnection)] {
        let since = Int64(Date().timeIntervalSince1970 * 1000) - 3 * 24 * 3_600_000
        return all.filter { $0.state == .connected }
            .flatMap { c in c.decks.filter { $0.state == .done && Int64($0.createdMs) >= since }.map { (deck: $0, connection: c) } }
            .sorted { $0.deck.createdMs > $1.deck.createdMs }
    }

    /// Open card decks on Macs without the task queue (older Macs). Newer Macs list
    /// their decks among their tasks.
    var untaskedOpenDecks: [(deck: DeckSummary, connection: DaemonConnection)] {
        openDecks.filter { $0.connection.humanTasksSupported != true }
    }

    /// `recentDoneDecks` on Macs without the task queue.
    var untaskedRecentDoneDecks: [(deck: DeckSummary, connection: DaemonConnection)] {
        recentDoneDecks.filter { $0.connection.humanTasksSupported != true }
    }

    /// Open tasks for people across connected machines, in queue order (overdue
    /// first, then by due time, then newest).
    var openTasks: [(task: TaskSummary, connection: DaemonConnection)] {
        tasks { $0.isOpen }
    }

    /// Closed tasks the Macs still list (done, cancelled, expired), newest first.
    var closedTasks: [(task: TaskSummary, connection: DaemonConnection)] {
        let now = Int64(Date().timeIntervalSince1970 * 1000)
        return all.filter { $0.state == .connected && $0.humanTasksSupported == true }
            .flatMap { c in c.closedTasks.map { (task: $0, connection: c) } }
            .sorted { TaskOrdering.precedes($0.task, $1.task, nowMs: now) }
    }

    /// Some connected Mac has more closed tasks to fetch.
    var canShowOlderClosedTasks: Bool {
        all.contains { $0.state == .connected && $0.canShowOlderClosedTasks }
    }

    var loadingOlderClosedTasks: Bool { all.contains { $0.loadingOlderClosed } }

    func showOlderClosedTasks() async {
        for c in all where c.state == .connected && c.canShowOlderClosedTasks {
            await c.loadOlderClosedTasks()
        }
    }

    private func tasks(_ keep: (TaskSummary) -> Bool) -> [(task: TaskSummary, connection: DaemonConnection)] {
        let now = Int64(Date().timeIntervalSince1970 * 1000)
        return all.filter { $0.state == .connected && $0.humanTasksSupported == true }
            .flatMap { c in c.humanTasks.filter(keep).map { (task: $0, connection: c) } }
            .sorted { TaskOrdering.precedes($0.task, $1.task, nowMs: now) }
    }

    func refreshDecks() async {
        for c in all where c.state == .connected {
            await c.refreshDecks()
        }
    }

    func request(_ session: String, on c: DaemonConnection) {
        owners[session] = c
        requestedSession = session
    }

    func push(_ session: String, on c: DaemonConnection) {
        owners[session] = c
        pushedSession = session
    }

    /// The app came to the front, or went away: every machine connects, or lets go
    /// (each then notifies instead).
    func setActive(_ on: Bool) {
        active = on
        #if os(iOS)
        if !on { appEnteredBackground() }
        #endif
        for c in all { if on { c.connect() } else { c.disconnect() } }
    }

    #if os(iOS)
    func appResumed() {
        foreground = true
        startPathMonitor()
        all.forEach { $0.appResumed() }
    }

    func appEnteredBackground() {
        foreground = false
        all.forEach { $0.appEnteredBackground() }
    }

    private func startPathMonitor() {
        guard pathMonitor == nil else { return }
        let monitor = NWPathMonitor()
        monitor.pathUpdateHandler = { [weak self] path in
            MainActor.assumeIsolated {
                guard let self else { return }
                let previous = self.lastPath
                self.lastPath = path
                guard self.active, let previous, previous != path else { return }
                self.all.forEach { $0.networkPathChanged() }
            }
        }
        monitor.start(queue: .main)
        pathMonitor = monitor
    }
    #endif

    func retryAll() { all.forEach { $0.retryNow() } }

    /// Ask every connected machine for its morning brief.
    func requestMorningBriefs() {
        for c in all { c.requestMorningBrief() }
    }

    /// Every machine's brief has been read.
    func markBriefsSeen() {
        for c in all where c.morningBrief != nil { c.markBriefSeen() }
    }

    /// Connected machines' morning briefs, in machine order.
    var morningBriefs: [(brief: MorningBrief, connection: DaemonConnection)] {
        all.filter { $0.state == .connected }
            .compactMap { c in c.morningBrief.map { (brief: $0, connection: c) } }
    }

    /// Request a "While you were away" digest from every machine since `sinceMs`.
    func requestDigest(sinceMs: Int64) {
        for c in all { c.requestDigest(sinceMs: sinceMs) }
    }

    /// Hide the "While you were away" section across all machines.
    func clearDigest() {
        for c in all { c.clearDigest() }
    }

    /// Digest items across all connected machines, newest first.
    var digestItems: [(item: DigestItem, session: SessionSummary?)] {
        all.filter { $0.state == .connected }
            .flatMap { c in (c.digest?.items ?? []).map { (item: $0, session: c.session($0.session)) } }
            .sorted { a, b in
                if a.item.lastMs != b.item.lastMs { return a.item.lastMs > b.item.lastMs }
                return a.item.session < b.item.session
            }
    }

    /// Fetch these sessions' conversations ahead, each from its machine, along with
    /// the newest few finished sessions so opening them is instant too.
    func preload(_ ids: [String]) {
        activePreload = ids
        syncPreload()
    }

    private func syncPreload() {
        let approvals = all.flatMap { $0.approvalSessions.map(\.id) }
        let want = activePreload + approvals + grouped.done.prefix(Self.donePreloadLimit).map(\.id)
        var byMachine: [ObjectIdentifier: [String]] = [:]
        var seen: Set<String> = []
        for id in want where seen.insert(id).inserted {
            if let c = ownerOf[id] ?? all.first(where: { $0.session(id) != nil }) {
                byMachine[ObjectIdentifier(c), default: []].append(id)
            }
        }
        for c in all {
            c.preload(byMachine[ObjectIdentifier(c)] ?? [])
        }
    }
}

/// Shared shortcut policy, independent of the UI and remote filesystem.
enum TerminalShortcut {
    /// Catalyst and the native Mac app share their app group, so the native
    /// global hotkey can reopen the directory last used in Workbench.
    static var defaults: UserDefaults {
        if let group = Bundle.main.object(forInfoDictionaryKey: "StyrmanAppGroup") as? String,
           !group.isEmpty, !group.hasPrefix("$("),
           let defaults = UserDefaults(suiteName: group) {
            return defaults
        }
        return .standard
    }

    static func folder(session: String?, last: String?, home: String?) -> String {
        [session, last, home].compactMap { $0 }.first { !$0.isEmpty } ?? "~"
    }

    static func reuseExcept(forceNew: Bool, openTabs: Set<String>, attached: Set<String>) -> [String]? {
        forceNew ? nil : openTabs.union(attached).sorted()
    }
}
