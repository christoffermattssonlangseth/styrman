import AVFoundation
import SwiftUI
#if DEBUG
import os

@MainActor
enum SwitchSignpost {
    private static let signposter = OSSignposter(subsystem: "styrman", category: .pointsOfInterest)
    private static var active: (id: String, state: OSSignpostIntervalState)?

    static func begin(_ id: String) {
        if let prev = active {
            signposter.endInterval("switch", prev.state)
            active = nil
        }
        let state = signposter.beginInterval("switch", "\(id, privacy: .public)")
        active = (id, state)
    }

    static func end(_ id: String) {
        guard let cur = active, cur.id == id else { return }
        signposter.endInterval("switch", cur.state)
        active = nil
    }
}
#endif

struct StopAllAgentsButton: View {
    @Environment(Machines.self) private var machines

    var body: some View {
        Button("Stop all", systemImage: "stop.circle", role: .destructive) {
            machines.requestStopAll()
        }
        .accessibilityLabel("Stop all agents")
    }
}

struct SessionListView: View {
    @Environment(Machines.self) private var machines
    @State private var showSettings = false
    @State private var showAbout = false
    @State private var showNewSession = false
    @State private var startingProject: MachineProject?
    @State private var renamingProject: MachineProject?
    @AppStorage(ProjectFilter.selectionKey) private var selectedProjectKey = ""
    @State private var showUsage = false
    @State private var showInbox = false
    @State private var showPipeline = false
    @State private var showResults = false
    private struct ActiveDeck: Identifiable {
        let id: String
        let titleHint: String?
        let connection: DaemonConnection
    }
    @State private var activeDeck: ActiveDeck?
    @State private var activeTask: ActiveTask?
    @State private var handoffTask: ActiveTask?
    @AppStorage(HiddenDecks.key) private var hiddenDeckIds = ""
    @AppStorage("decksExpanded") private var decksExpanded = false
    @State private var showNights = false
    @State private var showMorningBrief = false
    @State private var showJobs = false
    @State private var workloadMachine: WorkloadDestination?
    @State private var showForms = false
    @State private var pushedJob: Machines.RequestedJob?
    @State private var showTerminals = false
    @State private var showFileBrowser = false
    @State private var showFleet = false
    #if targetEnvironment(macCatalyst)
    @State private var sidebarNavigation = SidebarNavigation()
    @State private var shortcutTerminals = ShortcutTerminals()
    @State private var showShortcutTerminal = false
    @State private var newSessionAfterTerminal = false
    @State private var composerFocusGeneration = 0
    @State private var columnVisibility: NavigationSplitViewVisibility = .all
    private var path: [String] {
        get { sidebarNavigation.path }
        nonmutating set { sidebarNavigation.path = newValue }
    }
    private var isMacSidebar: Bool {
        #if DEBUG
        !snapshotSingleColumn
        #else
        true
        #endif
    }
    #else
    @State private var path: [String] = []
    private var isMacSidebar: Bool { false }
    #endif
    /// A look that zooms a row into its conversation pairs the two in this space.
    @Namespace private var zoomSpace
    /// Sections folded shut (Done starts so).
    @State private var folded: Set<String> = ["Done", QuietSessions.title]
    /// The done sessions "Remove all" asks about (they stop being shared).
    @State private var removingDone: [SessionSummary] = []
    /// Sessions whose older helpers are unfolded.
    @State private var openHelpers: Set<String> = []
    /// Sessions whose helpers you've shown (helpers start folded away, behind the
    /// count next to their session).
    @State private var shownHelpers: Set<String> = []
    /// Sessions whose helpers are all hidden: every one you haven't shown.
    private var shutHelpers: Set<String> { Set(all.map(\.id)).subtracting(shownHelpers) }
    @State private var ending: SessionSummary?
    @State private var renaming: SessionSummary?
    @State private var reauthMachine: DaemonConnection?
    @State private var order = SessionOrder.shared
    #if targetEnvironment(macCatalyst)
    @Environment(\.openWindow) private var openWindow
    #endif

    // Every machine's sessions together (worked out once per change, in Machines):
    // what needs you comes first wherever it runs.
    private var selectedProject: MachineProject? {
        guard !selectedProjectKey.isEmpty else { return nil }
        return machines.all.lazy.flatMap { MachineProject.on($0) }.first { $0.id == selectedProjectKey }
    }
    /// The repo picked on the Lead row (nil: all).
    @State private var leadRepo: String?
    /// The picked repo, only while the Lead row (the way to clear it) is shown.
    private var activeLeadRepo: String? { machines.leadIndex.row == nil ? nil : leadRepo }
    /// A picked repo replaces the project filter (picking a project clears the repo).
    private var projectFilter: ProjectFilter {
        ProjectFilter(projectID: activeLeadRepo == nil ? selectedProject?.project.id : nil)
    }
    private func inLeadRepo(_ sessions: [SessionSummary]) -> [SessionSummary] {
        machines.leadIndex.filter(sessions, repo: activeLeadRepo, includePinnedLead: true)
    }
    private func listSessions(_ sessions: [SessionSummary]) -> [SessionSummary] {
        machines.leadIndex.filter(sessions, repo: nil)
    }
    private var all: [SessionSummary] { inLeadRepo(projectFilter.sessions(in: machines.sessions)) }
    private var orderedSessions: [SessionSummary] { inLeadRepo(projectFilter.sessions(in: order.ordered(machines.sessions))) }
    /// Everything not done, in one list: where something happened last on top
    /// (each row shows whether it works or waits for you).
    private var active: [SessionSummary] { inLeadRepo(projectFilter.sessions(in: machines.activeSessions)) }
    private var done: [SessionSummary] { inLeadRepo(projectFilter.sessions(in: machines.grouped.done)) }
    /// Now, for what counts as quiet: moves on with each change to the list, so a
    /// session settles into Quiet the next time anything updates.
    private var nowMs: Int64 { Int64(Date().timeIntervalSince1970 * 1000) }
    /// The machine a session is on.
    private func owner(_ id: String) -> DaemonConnection { machines.connection(for: id) }
    /// A machine with something to say (an error from what you asked of it).
    private var erring: DaemonConnection? { machines.all.first { $0.lastError != nil } }

    /// Command instead of the chats: every agent in one feed, one message box.
    @AppStorage("commandMode") private var commandMode = false
    @Environment(\.startDemo) private var startDemo
    #if DEBUG
    /// Phone-style single-column list for snapshot tests on Mac Catalyst (where `chats`
    /// uses `NavigationSplitView` and collapses to the empty detail pane at phone width).
    private var snapshotSingleColumn = false

    init(snapshotSingleColumn: Bool = false) {
        self.snapshotSingleColumn = snapshotSingleColumn
    }
    #endif

    var body: some View {
        #if DEBUG
        if snapshotSingleColumn {
            NavigationStack {
                sessions
            }
        } else if commandMode && !machines.isDemo {
            CommandView(open: { id in
                commandMode = false
                show(id)
            }, close: { commandMode = false }).waitingPresentation()
        } else {
            chats.waitingPresentation(sessionId: path.isEmpty ? nil : (machines.activeSessionId ?? path.last))
        }
        #else
        if commandMode && !machines.isDemo {
            CommandView(open: { id in
                commandMode = false
                show(id)
            }, close: { commandMode = false }).waitingPresentation()
        } else {
            chats.waitingPresentation(sessionId: path.isEmpty ? nil : (machines.activeSessionId ?? path.last))
        }
        #endif
    }

    @ViewBuilder private var chats: some View {
        #if targetEnvironment(macCatalyst)
        // The Mac: sessions on the left, the open one on the right. `path` is the
        // same as on the phone: its first id is the open session, the rest are
        // opened on top of it (a helper's chat).
        NavigationSplitView(columnVisibility: $columnVisibility) {
            sessions
                .navigationSplitViewColumnWidth(min: 240, ideal: SidebarWidth.saved, max: 440)
                .background(SidebarWidth())
                // The list's buttons in a bar of their own: in the Mac's toolbar
                // they crash its layout once a session is open beside them.
                .safeAreaInset(edge: .bottom, spacing: 0) { macBar }
        } detail: {
            CatalystSessionDetail(navigation: sidebarNavigation)
                .environment(\.conversationFocusBlocked, showShortcutTerminal)
                .environment(\.conversationFocusGeneration, composerFocusGeneration)
        }
        .sheet(isPresented: $showShortcutTerminal, onDismiss: {
            composerFocusGeneration += 1
            if newSessionAfterTerminal { newSessionAfterTerminal = false; showNewSession = true }
        }) {
            ShortcutTerminalTabs(model: shortcutTerminals, hide: { showShortcutTerminal = false })
                .macSheet(width: 860, height: 520)
                .background {
                    VStack {
                        Button("Open Terminal") { openShortcutTerminal() }
                            .keyboardShortcut("t")
                        Button("Toggle Terminal") { showShortcutTerminal = false }
                            .keyboardShortcut("`", modifiers: .control)
                        Button("New Session") { newSessionAfterTerminal = true; showShortcutTerminal = false }
                            .keyboardShortcut("n")
                    }.opacity(0)
                }
        }
        .onChange(of: sidebarNavigation.selected, initial: true) { _, selected in
            machines.activeSessionId = selected
        }
        #else
        NavigationStack(path: $path) {
            sessions
                // Each session talks to its own machine.
                .navigationDestination(for: String.self) { id in
                    FamilyHost(start: id, elsewhere: { path = HelperNavigation.go(to: $0, in: path) },
                               onShow: { machines.activeSessionId = $0 })
                        .onAppear { machines.activeSessionId = id }
                        .onChange(of: id) { _, newId in machines.activeSessionId = newId }
                        .environment(owner(id))
                        .modifier(LookZoom(id: id, namespace: zoomSpace, destination: true))
                }
        }
        // Back on the list: no session is showing (the waiting bar hides none).
        .onChange(of: path.isEmpty) { _, empty in if empty { machines.activeSessionId = nil } }
        #endif
    }

    /// Presents a task. A task row or a push can arrive while another sheet is up: close those
    /// first and present on the next run loop, so the tap is not lost.
    private func openTask(_ active: ActiveTask) {
        let other = showInbox || activeDeck != nil || handoffTask != nil || showUsage || showMorningBrief
        showInbox = false
        activeDeck = nil
        handoffTask = nil
        showUsage = false
        showMorningBrief = false
        if other {
            DispatchQueue.main.async { activeTask = active }
        } else {
            activeTask = active
        }
    }

    private func openInboxFromTask() {
        if activeTask != nil {
            activeTask = nil
            DispatchQueue.main.async { showInbox = true }
        } else {
            showInbox = true
        }
    }

    /// Opening a session from the list: on its own on the Mac, on top on the phone.
    private func show(_ id: String) {
        #if targetEnvironment(macCatalyst)
        #if DEBUG
        SwitchSignpost.begin(id)
        #endif
        path = [id]
        #else
        path.append(id)
        #endif
    }

    private var sessions: some View {
            // Three type-erased pieces: one chain of ~45 sheets and modifiers was too deep
            // a generic type for the iPhone's launch stack (2026-12-20).
            AnyView(sessionsSheetsLater)
                .refreshable {
                    machines.retryAll()
                    await machines.refreshDecks()
                    // Forget hidden decks the machines no longer have (only when every
                    // machine answered, so an offline one doesn't unhide its decks).
                    if machines.all.allSatisfy({ $0.state == .connected }) {
                        let known = Set(machines.all.flatMap { $0.decks.map(\.id) + $0.humanTasks.map(\.id) })
                        hiddenDeckIds = HiddenDecks.pruned(hiddenDeckIds, known: known)
                    }
                }
                .onChange(of: machines.requestedSession, initial: true) { _, id in open(id) }
                .onChange(of: machines.requestedInbox) { _, openInbox in
                    if openInbox {
                        machines.requestedInbox = false
                        showInbox = true
                    }
                }
                .onChange(of: machines.requestedUsage, initial: true) { _, open in
                    if open {
                        showUsage = true
                        machines.requestedUsage = false
                    }
                }
                .onChange(of: machines.requestedMorningBrief, initial: true) { _, open in
                    if open {
                        machines.requestedMorningBrief = false
                        showMorningBrief = true
                    }
                }
                .onChange(of: machines.requestedJob, initial: true) { _, request in
                    guard let request else { return }
                    machines.requestedJob = nil
                    pushedJob = request
                }
                .onChange(of: machines.requestedDeck, initial: true) { _, req in
                    guard let req else { return }
                    machines.requestedDeck = nil
                    let conn = machines.connection(forDeck: req.id, machine: req.machine)
                    let titleHint = conn.decks.first(where: { $0.id == req.id })?.title
                    showInbox = false
                    activeDeck = ActiveDeck(id: req.id, titleHint: titleHint, connection: conn)
                }
                .onChange(of: machines.pushedSession) { _, id in
                    guard let id else { return }
                    if path.last != id { path.append(id) }
                    machines.pushedSession = nil
                }
                .task { if !machines.isDemo { await AppDelegate.enablePush() } }
                // Fetch the active sessions' conversations ahead, so opening one is instant.
                .onChange(of: machines.activePreloadIDs, initial: true) { _, ids in machines.preload(ids) }
                #if DEBUG && targetEnvironment(macCatalyst)
                // Profiling hook: STYR_CYCLE=1 switches through the first 6 sessions every 1.2s.
                .task {
                    guard ProcessInfo.processInfo.environment["STYR_CYCLE"] == "1" else { return }
                    var i = 0
                    while !Task.isCancelled {
                        let top = all.filter { $0.helperOf == nil }
                        let picks = Array((top.isEmpty ? all : top).prefix(6))
                        if !picks.isEmpty {
                            let id = picks[i % picks.count].id
                            if path != [id] {
                                SwitchSignpost.begin(id)
                                path = [id]
                            }
                            i += 1
                        }
                        try? await Task.sleep(for: .milliseconds(1200))
                    }
                }
                #endif
                #if DEBUG
                // UI automation (simulator): STYR_OPEN_FIRST=1 opens the first session once it appears.
                .onChange(of: all.first?.id) { _, id in
                    if let id, path.isEmpty, ProcessInfo.processInfo.environment["STYR_OPEN_FIRST"] == "1" {
                        path = [id]
                    }
                }
                // Screenshots (simulator): STYR_OPEN=<part of a session's native id> opens it;
                // STYR_SHOW=new|usage|settings opens that sheet.
                .onChange(of: all.count, initial: true) { _, _ in
                    let env = ProcessInfo.processInfo.environment
                    if let want = env["STYR_OPEN"], path.isEmpty,
                       let s = all.first(where: { $0.nativeId.contains(want) }) {
                        path = [s.id]
                    }
                    switch env["STYR_SHOW"] {
                    case "new": showNewSession = true
                    case "usage": showUsage = true
                    case "settings": showSettings = true
                    case "deck":
                        if activeDeck == nil, let first = machines.openDecks.first {
                            activeDeck = ActiveDeck(id: first.deck.id, titleHint: first.deck.title, connection: first.connection)
                        }
                    default: break
                    }
                }
                #endif
    }

    private var sessionsSheetsLater: some View {
            AnyView(sessionsSheetsFirst)
                .waitingSheet(item: $workloadMachine) { destination in
                    WorkloadSheet(connection: destination.connection)
                }
                .waitingSheet(isPresented: $showJobs) {
                    JobsView { id, conn in
                        showJobs = false
                        machines.request(id, on: conn)
                    }
                }
                .waitingSheet(item: $pushedJob) { request in
                    PushedJobSheet(request: request) { id, conn in
                        pushedJob = nil
                        machines.request(id, on: conn)
                    }
                }
                .waitingSheet(isPresented: $showMorningBrief) {
                    NavigationStack {
                        MorningBriefView(
                            open: { id, conn in showMorningBrief = false; machines.request(id, on: conn) },
                            openDeck: { id, title, conn in
                                showMorningBrief = false
                                activeDeck = ActiveDeck(id: id, titleHint: title, connection: conn)
                            },
                            openTask: { task, conn in
                                showMorningBrief = false
                                openTask(ActiveTask(task: task, connection: conn))
                            }
                        )
                    }
                    .macSheet(width: 560, height: 620)
                }
                .waitingSheet(isPresented: $showFileBrowser) {
                    FilesMachinesSheet().environment(machines).macSheet(width: 640, height: 620)
                }
                .waitingSheet(isPresented: $showTerminals) {
                    TerminalsSheet().environment(machines).macSheet(width: 860, height: 600)
                }
                .waitingSheet(isPresented: $showFleet) {
                    FleetView(onOpenSession: { id in showFleet = false; show(id) })
                        .macSheet(width: 860, height: 660)
                }
                .waitingSheet(isPresented: $showSettings) { SettingsView().macSheet(width: 540, height: 600) }
                .waitingSheet(isPresented: $showAbout) { AboutView().macSheet(width: 440, height: 420) }
                .waitingSheet(isPresented: $showNewSession) { NewSessionView(prefillCurrentFolder: isMacSidebar).macSheet(width: 520, height: 580) }
                .waitingSheet(item: $startingProject) { project in
                    NewSessionView(project: project).macSheet(width: 520, height: 580)
                }
                .renameProject($renamingProject)
                .projectErrors(on: machines.all)
                .waitingSheet(item: $reauthMachine) { ReauthSheet(connection: $0).macSheet(width: 460, height: 420) }
    }

    private var sessionsSheetsFirst: some View {
            list
                .confirmationDialog("End this session?", isPresented: endingShown, titleVisibility: .visible,
                                    presenting: ending) { s in
                    Button("End session", role: .destructive) { owner(s.id).endSession(s.id) }
                } message: { s in
                    Text(EndSessionText.message(s))
                }
                .alert("Styrman", isPresented: errorShown) {
                    Button("OK") { erring?.lastError = nil }
                } message: {
                    Text(erring.map { e in machines.several ? "\(e.host): \(e.lastError ?? "")" : e.lastError ?? "" } ?? "")
                }
                .renameSession($renaming)
                .navigationTitle("Styrman")
                #if !targetEnvironment(macCatalyst)
                .toolbar { toolbar }
                // A solid bar: rows scroll away under it instead of showing through
                // behind the floating glass buttons.
                .toolbarBackground(Theme.canvas, for: .navigationBar)
                .toolbarBackgroundVisibility(.visible, for: .navigationBar)
                #endif
                .waitingSheet(isPresented: $showUsage) { UsageView().macSheet(width: 520, height: 560) }
                .waitingSheet(isPresented: $showInbox) {
                    NavigationStack {
                        InboxView(
                            open: { id in showInbox = false; show(id) },
                            openJobSession: { id, conn in
                                showInbox = false
                                machines.request(id, on: conn)
                            },
                            openDeck: { deck, conn in
                                showInbox = false
                                activeDeck = ActiveDeck(id: deck.id, titleHint: deck.title, connection: conn)
                            },
                            openTask: { task, conn in
                                showInbox = false
                                openTask(ActiveTask(task: task, connection: conn))
                            }
                        )
                            .toolbar {
                                ToolbarItem(placement: .cancellationAction) {
                                    Button("Close") { showInbox = false }
                                        .keyboardShortcut(.cancelAction)
                                }
                            }
                    }
                    .macSheet(width: 560, height: 580)
                }
                .waitingSheet(item: $activeDeck) { active in
                    DeckView(deckId: active.id, titleHint: active.titleHint)
                        .environment(active.connection)
                        .macSheet(width: 540, height: 700)
                }
                .waitingSheet(item: $activeTask) { active in
                    TaskSheet(task: active.task, initialDetail: active.initialDetail)
                        .environment(active.connection)
                        .macSheet(width: 540, height: 700)
                }
                .modifier(TaskNotificationRouting(openTask: openTask, openInbox: openInboxFromTask))
                .waitingSheet(item: $handoffTask) { active in
                    TaskHandoffSheet(task: active.task)
                        .environment(active.connection)
                        .macSheet(width: 460, height: 520)
                }
                .waitingSheet(isPresented: $showPipeline) { PipelineView().macSheet(width: 560, height: 560) }
                .waitingSheet(isPresented: $showResults) { ResultsView().macSheet(width: 760, height: 640) }
                .waitingSheet(isPresented: $showNights) { NightsView().macSheet(width: 780, height: 660) }
                .waitingSheet(isPresented: $showForms) {
                    FormsView { id, conn in
                        showForms = false
                        machines.request(id, on: conn)
                    }
                }
    }

    // Kept apart from `body`: in one expression it's too much for the type checker.
    private var list: some View {
        // Two type-erased halves: the list's full generic type overflowed the
        // iPhone's 1 MB main-thread stack at launch (2026-12-20). AnyView keeps
        // each half's rows as separate list rows.
        List {
            AnyView(listTopRows)
            AnyView(listSessionRows)
            // Open tasks sit under the sessions (after Quiet and Done).
            AnyView(listBottomRows)
        }
        .onAppear {
            folded = machines.isDemo ? [] : SessionSection.migrateFolded(folded)
        }
        // The picked repo goes when the Lead ends or the repo has no line any more, and
        // when a project is picked.
        .onChange(of: machines.leadIndex) { _, index in
            if let repo = leadRepo, index.row?.repos.contains(where: { $0.repo == repo }) != true { leadRepo = nil }
        }
        .onChange(of: selectedProjectKey) { _, _ in leadRepo = nil }
        .listStyle(.plain)
        .scrollContentBackground(.hidden)
        .background(HomeBackground())
        // Only sessions moving (joining, leaving, changing section) animate.
        .animation(.snappy, value: machines.layout)
        .overlay { emptyListNotice }
        // Only a connection that stays down gets a word; quick reconnects (coming
        // back to the app) don't.
        .overlay(alignment: .bottom) { connectionPillOverlay }
        .animation(.snappy, value: machines.all.map(\.troubled))
    }

    @ViewBuilder
    private var listTopRows: some View {
            #if targetEnvironment(macCatalyst)
            // Like Mail's mailboxes: the places that aren't a session, on top.
            if isMacSidebar {
                let inboxCount = self.inboxCount
                VStack(spacing: 0) {
                    MacSidebarPlace(title: "Inbox", symbol: inboxCount == 0 ? "tray" : "tray.full",
                                    badge: inboxCount) { showInbox = true }
                    MacSidebarPlace(title: "Jobs", symbol: "clock.arrow.circlepath") { showJobs = true }
                    MacSidebarPlace(title: "Forms", symbol: "list.bullet.rectangle") { showForms = true }
                    MacSidebarPlace(title: "Morning brief", symbol: "sun.horizon") { showMorningBrief = true }
                    MacSidebarPlace(title: "Command", symbol: "sparkles") { commandMode = true }
                    MacSidebarPlace(title: "Pipeline", symbol: "checklist") { showPipeline = true }
                    MacSidebarPlace(title: "Results", symbol: "photo.on.rectangle.angled") { showResults = true }
                    MacSidebarPlace(title: "Night runs", symbol: "moon.stars") { showNights = true }
                    MacSidebarPlace(title: "Terminal", symbol: "apple.terminal") { showTerminals = true }
                    MacSidebarPlace(title: "Fleet", symbol: "point.3.connected.trianglepath.dotted") { showFleet = true }
                }
                .plainRow(top: 4, bottom: 6)
            }
            #endif
            SummaryHeader()
                .plainRow(top: 2, bottom: 4)
            projectChips
            // Each big block is its own small View, so this list's generic type stays
            // shallow (a deep one overflowed the phone's stack resolving its metadata).
            // Pinned lead session with a line per repo; nothing at all without one.
            LeadSection(row: machines.leadIndex.row, selectedRepo: leadRepo, open: { show($0) }) { repo in
                withAnimation { leadRepo = repo }
            }
            // Under the Lead row (or where it would be): what's being worked on.
            // The section reads the Work index itself, so this list doesn't.
            WorkSection(machines: machines) { target in
                switch target {
                case .session(_, let id): show(id) // its Mac is gone: wherever it is now
                case .jobs: showJobs = true
                case .nights: showNights = true
                }
            }
            ConnectionNoticeRows(connections: machines.all, several: machines.several,
                                 openWorkload: { workloadMachine = machines.workloadDestination($0) }) { show($0) }
            // Macs with the task queue list their decks among their tasks (below); older
            // ones list their decks here as before.
            DeckRows(
                shown: machines.untaskedOpenDecks.filter { !HiddenDecks.ids(hiddenDeckIds).contains($0.deck.id) },
                several: machines.several,
                expanded: decksExpanded,
                toggle: { withAnimation(.snappy) { decksExpanded.toggle() } },
                hide: { id in withAnimation { hiddenDeckIds = HiddenDecks.adding(id, to: hiddenDeckIds) } },
                open: { entry in
                    activeDeck = ActiveDeck(id: entry.deck.id, titleHint: entry.deck.title, connection: entry.connection)
                }
            )
            MachineNoticeRows(connections: machines.all, several: machines.several) { reauthMachine = $0 }
    }

    /// The open tasks, after the sessions (Quiet and Done included).
    @ViewBuilder
    private var listBottomRows: some View {
            taskRows
    }

    @ViewBuilder
    private var listSessionRows: some View {
            if !machines.isDemo && order.mode == .fixed {
                // One list in your order: nothing moves unless you move it.
                let tops = orderedSessions
                let topIds = Set(tops.map(\.id))
                // Ones quiet for a while fold away at the bottom (tap to open).
                cardsWithQuietSection(listSessions(tops + all.filter { !topIds.contains($0.id) }), arranging: true)
            } else {
                cardsWithQuietSection(listSessions(active))
                group(SessionSection.done.title, listSessions(done))
            }
    }

    @ViewBuilder
    private var emptyListNotice: some View {
        if machines.sessions.isEmpty && selectedProject == nil && machines.all.contains(where: { $0.state == .connected && $0.sessionsLoaded }) {
            ContentUnavailableView {
                Label { Text("No shared sessions") } icon: { WheelMark(size: 56) }
            } description: {
                Text("Type **/styr** in Claude Code, Codex or agy on \(machines.several ? "your machines" : machines.current.host), or start one with **+**.")
            }
            .padding(.top, 120)
        }
    }

    @ViewBuilder
    private var connectionPillOverlay: some View {
        if !machines.several, machines.current.troubled, machines.current.state != .unauthorized {
            ConnectionPill().environment(machines.current).padding(.bottom, 12)
                .transition(.move(edge: .bottom).combined(with: .opacity))
        }
    }

    /// Open tasks for people (not hidden), in queue order; several fold into one row.
    @ViewBuilder
    private var taskRows: some View {
        let hidden = HiddenDecks.ids(hiddenDeckIds)
        let shownTasks = machines.openTasks.filter { !hidden.contains($0.task.id) }
        if shownTasks.count > 1 {
            let now = Int64(Date().timeIntervalSince1970 * 1000)
            TaskGroupHeader(
                count: shownTasks.count,
                overdue: shownTasks.filter { $0.task.isOverdue(nowMs: now) }.count,
                expanded: decksExpanded
            ) {
                withAnimation(.snappy) { decksExpanded.toggle() }
            }
            .plainRow(top: 4, bottom: 4)
        }
        if shownTasks.count <= 1 || decksExpanded {
            ForEach(shownTasks, id: \.task.id) { entry in
                TaskSummaryRow(
                    task: entry.task,
                    machine: machines.several ? entry.connection.host : nil,
                    myPersonId: entry.connection.currentTeamPerson?.id,
                    teamMode: entry.connection.teamModeSupported
                ) {
                    openTask(ActiveTask(task: entry.task, connection: entry.connection))
                }
                .taskRowActions(entry.task, connection: entry.connection,
                                handOff: { handoffTask = ActiveTask(task: entry.task, connection: entry.connection) },
                                hide: { withAnimation { hiddenDeckIds = HiddenDecks.adding(entry.task.id, to: hiddenDeckIds) } })
                .plainRow(top: 4, bottom: 4)
            }
        }
    }

    /// Agents waiting for you, as the Inbox lists them, plus any digest rows and open decks.
    private var inboxCount: Int {
        let cleared = InboxCleared.load()
        return max(WaitingRequest.count(in: machines),
                   machines.all.filter { $0.state == .connected }.reduce(0) { count, connection in
                       let shown = cleared.merging(Array(connection.doneMarks.values))
                       return count + connection.inboxCandidates.count { $0.status == .needsApproval || !shown.isCleared($0) }
                   })
            + machines.digestItems.count
            + machines.branchInbox.count + machines.jobInbox.count + machines.jobFileInbox.count
            + machines.untaskedOpenDecks.filter { !HiddenDecks.ids(hiddenDeckIds).contains($0.deck.id) }.count
            + machines.openTasks.filter { !HiddenDecks.ids(hiddenDeckIds).contains($0.task.id) }.count
    }

    private func inboxIcon(inboxCount: Int) -> some View {
        Image(systemName: inboxCount == 0 ? "tray" : "tray.full")
            .overlay(alignment: .topTrailing) {
                if inboxCount > 0 {
                    Text("\(inboxCount)")
                        .font(.caption2.weight(.bold)).monospacedDigit()
                        .foregroundStyle(Theme.onSolid)
                        .padding(.horizontal, 5).padding(.vertical, 1)
                        .background(Theme.attention, in: Capsule())
                        .offset(x: 8, y: -6)
                }
            }
    }

    @ToolbarContentBuilder private var toolbar: some ToolbarContent {
        ToolbarItem(placement: .topBarLeading) {
            Button { showAbout = true } label: { WheelMark(size: 26) }
                .accessibilityLabel("About Styrman")
                .disabled(machines.isDemo)
        }
        // On the left, on its own: on an iPhone the right side is full, and a sixth
        // button there drops into an overflow menu where nobody finds it.
        ToolbarItem(placement: .topBarLeading) {
            StartLeadMenu(connection: machines.current, showStartLead: true,
                          newSession: { showNewSession = true }) {
                Image(systemName: "plus")
            }
            .accessibilityLabel("New session")
            .disabled(machines.isDemo || !machines.all.contains { $0.state == .connected })
        }
        ToolbarItem(placement: .topBarTrailing) {
            let inboxCount = self.inboxCount
            Button { showInbox = true } label: { inboxIcon(inboxCount: inboxCount) }
                .accessibilityLabel(inboxCount == 0 ? "Inbox" : "Inbox, \(inboxCount) waiting")
        }
        if !machines.isDemo {
            ToolbarItem(placement: .topBarTrailing) {
                Button { commandMode = true } label: { Image(systemName: "sparkles") }
                    .accessibilityLabel("Command")
            }
        }
        // Few enough buttons that iOS never folds them into its own overflow ⋯, which
        // is rebuilt whenever any agent updates and then doesn't open. This menu's
        // content never changes, so it stays put while you tap.
        ToolbarItem(placement: .topBarTrailing) {
            Menu {
                StopAllAgentsButton()
                Button { showJobs = true } label: { Label("Jobs", systemImage: "clock.arrow.circlepath") }
                Button { showForms = true } label: { Label("Forms", systemImage: "list.bullet.rectangle") }
                Button { showMorningBrief = true } label: { Label("Morning brief", systemImage: "sun.horizon") }
                Button { showResults = true } label: { Label("Results", systemImage: "photo.on.rectangle.angled") }
                Button { showTerminals = true } label: { Label("Terminal", systemImage: "apple.terminal") }
                Button { showFileBrowser = true } label: { Label("Files", systemImage: "folder") }
                if !machines.isDemo {
                    Button { showPipeline = true } label: { Label("Pipeline", systemImage: "checklist") }
                    Button { showNights = true } label: { Label("Night runs", systemImage: "moon.stars") }
                    if UIDevice.current.userInterfaceIdiom == .pad {
                        Button { showFleet = true } label: { Label("Fleet", systemImage: "point.3.connected.trianglepath.dotted") }
                    }
                    Button { showUsage = true } label: { Label("Usage", systemImage: "chart.bar") }
                    Divider()
                    if let startDemo {
                        #if !targetEnvironment(macCatalyst)
                        Button("Try a demo", systemImage: "play.circle", action: startDemo)
                        #endif
                    }
                    LooksWrongButton()
                    Button { showSettings = true } label: { Label("Settings", systemImage: "gearshape") }
                }
            } label: { Image(systemName: "ellipsis.circle") }
                .accessibilityLabel("More")
        }
    }

    #if targetEnvironment(macCatalyst)
    /// The sessions in the order the list shows them (folded sections and helpers left out).
    private var shownOrder: [String] {
        // The same groups the list draws (busy, Quiet, Done), skipping folded ones:
        // ⌘↓/⌘↑ and ⌘1… never land on a session the list has tucked away.
        func split(_ items: [SessionSummary]) -> [(String, [SessionSummary])] {
            let parts = QuietSessions.split(items, families: SessionFamilies(items), nowMs: nowMs)
            return [("", parts.busy), (QuietSessions.title, parts.quiet)]
        }
        let groups: [(String, [SessionSummary])]
        if !machines.isDemo && order.mode == .fixed {
            let tops = orderedSessions
            let topIds = Set(tops.map(\.id))
            groups = split(tops + all.filter { !topIds.contains($0.id) })
        } else {
            groups = split(active) + [(SessionSection.done.title, done)]
        }
        return Self.navigationOrder(groups, folded: folded, open: openHelpers, shut: shutHelpers)
    }


    /// The Mac's compact sidebar footer bar (with ⌘N, ⌘I, ⌘, and hover feedback).
    private var macBar: some View {
        VStack(spacing: 0) {
            Divider().overlay(Theme.hairline)
            HStack(spacing: 4) {
                StartLeadMenu(connection: machines.shortcutConnection, showStartLead: true,
                              newSession: { showNewSession = true }) {
                    Label("New", systemImage: "plus")
                        .font(.footnote.weight(.medium))
                        .padding(.horizontal, 8)
                        .padding(.vertical, 5)
                }
                .menuStyle(.button)
                .menuIndicator(.hidden)
                .macHoverHighlight(cornerRadius: 6)
                .help("New Session (⌘N)")
                .disabled(machines.isDemo || !machines.all.contains { $0.state == .connected })
                if machines.stoppableCount > 0 {
                    StopAllAgentsButton()
                        .font(.footnote.weight(.medium))
                        .foregroundStyle(Theme.error)
                        .macHoverHighlight(cornerRadius: 6)
                        .help("Stop All Agents (⌥⌘.)")
                }
                // Inbox, Command and Pipeline are the sidebar's first rows; Usage
                // and Settings live in the menu bar (View, Styrman → Settings… ⌘,).
                Spacer(minLength: 4)
            }
            .font(.subheadline)
            .foregroundStyle(Theme.textPrimary)
            .buttonStyle(.plain)
            .padding(.horizontal, 10)
            .padding(.vertical, 7)
            .background(Theme.canvas)
        }
        // Menu-bar commands for the session list and window navigation.
        .onChange(of: machines.macCommand?.id) { _, _ in
            switch machines.macCommand?.command {
            case .newSession:
                if showShortcutTerminal { newSessionAfterTerminal = true; showShortcutTerminal = false }
                else { showNewSession = true }
            case .openTerminal: openShortcutTerminal()
            case .globalTerminal: openShortcutTerminal(global: true)
            case .toggleTerminal:
                if showShortcutTerminal { showShortcutTerminal = false }
                else { openShortcutTerminal() }
            case .toggleSidebar:
                withAnimation(Theme.Motion.snappy) {
                    columnVisibility = columnVisibility == .detailOnly ? .all : .detailOnly
                }
            case .showJobs: showJobs = true
            case .showWorkload(let id): workloadMachine = machines.workloadDestination(id)
            case .showInbox: showInbox = true
            case .showUsage: showUsage = true
            case .open(let n): if let id = shownOrder.dropFirst(n - 1).first { path = [id] }
            case .step(let by):
                let ids = shownOrder
                guard !ids.isEmpty else { break }
                // From the open session to its neighbour, stopping at the ends; with
                // none open, the first (down) or the last (up).
                let next = path.first.flatMap { ids.firstIndex(of: $0) }
                    .map { min(max($0 + by, 0), ids.count - 1) } ?? (by > 0 ? 0 : ids.count - 1)
                if path.first != ids[next] { path = [ids[next]] }
            default: break
            }
        }
    }
    private func openShortcutTerminal(global: Bool = false) {
        let conn = global ? machines.lastTerminalConnection : machines.shortcutConnection
        let folder = global ? TerminalShortcut.folder(session: nil, last: conn.lastTerminalFolder, home: conn.folders?.home) : machines.shortcutFolder
        shortcutTerminals.open(on: conn, folder: folder, forceNew: !global && showShortcutTerminal && shortcutTerminals.focused)
        showShortcutTerminal = true
    }
    #endif

    private var endingShown: Binding<Bool> {
        Binding(get: { ending != nil }, set: { if !$0 { ending = nil } })
    }

    private var errorShown: Binding<Bool> {
        Binding(get: { erring != nil && path.isEmpty },
                set: { if !$0 { erring?.lastError = nil } })
    }

    /// From a notification, the Live Activity or the widget: on top of everything.
    private func open(_ id: String?) {
        guard let id else { return }
        showSettings = false
        showUsage = false
        showInbox = false
        showNewSession = false
        startingProject = nil
        path = [id]
        machines.requestedSession = nil
    }

    @ViewBuilder
    private var projectChips: some View {
        let groups = machines.all.map { MachineProject.on($0) }.filter { !$0.isEmpty }
        if !groups.isEmpty {
            let selected = activeLeadRepo == nil ? selectedProject : nil
            ScrollView(.horizontal) {
                HStack(alignment: .bottom, spacing: 12) {
                    projectChip("All", selected: selected == nil) { selectedProjectKey = "" }
                    ForEach(groups, id: \.first?.id) { group in
                        VStack(alignment: .leading, spacing: 4) {
                            if machines.several, let machine = group.first?.connection {
                                Text(machine.host)
                                    .font(.caption)
                                    .foregroundStyle(.secondary)
                            }
                            HStack(spacing: 6) {
                                ForEach(group) { item in
                                    projectChip(item.project.name, selected: selected?.id == item.id) {
                                        selectedProjectKey = item.id
                                    }
                                    .contextMenu {
                                        ProjectMenu(item: item, rename: { renamingProject = item },
                                                    start: { startingProject = item })
                                    }
                                }
                            }
                        }
                    }
                }
            }
            .scrollIndicators(.hidden)
            .plainRow()
            let waiting = selected == nil ? 0 : projectFilter.waitingElsewhere(
                in: WaitingRequest.all(in: machines).map(\.session)
            )
            if waiting > 0 {
                Button("\(waiting) waiting elsewhere") { selectedProjectKey = "" }
                    .font(.footnote)
                    .plainRow()
            }
            if selected != nil, activeLeadRepo == nil, all.isEmpty {
                Text("No shared sessions in this project")
                    .font(.footnote)
                    .foregroundStyle(.secondary)
                    .plainRow()
            }
        }
    }

    private func projectChip(_ title: String, selected: Bool, action: @escaping () -> Void) -> some View {
        Button(title, action: action)
            .buttonStyle(.bordered)
            .buttonBorderShape(.capsule)
            .tint(selected ? Color.accentColor : Color.secondary)
            .accessibilityAddTraits(selected ? .isSelected : [])
    }

    @ViewBuilder
    private func cardsWithQuietSection(_ items: [SessionSummary], arranging: Bool = false) -> some View {
        let families = SessionFamilies(items)
        let split = QuietSessions.split(items, families: families, nowMs: nowMs)
        cards(split.busy, families: split.quiet.isEmpty ? families : nil, arranging: arranging)
        group(QuietSessions.title, split.quiet, families: split.busy.isEmpty ? families : nil)
    }

    @ViewBuilder
    private func group(_ title: String, _ items: [SessionSummary], families: SessionFamilies? = nil) -> some View {
        if !items.isEmpty {
            let shut = folded.contains(title)
            HStack(spacing: 6) {
                Button {
                    withAnimation(.snappy) {
                        if shut { folded.remove(title) } else { folded.insert(title) }
                    }
                } label: {
                    HStack(spacing: 6) {
                        SectionTitle(title: title, count: items.count)
                        Image(systemName: "chevron.down")
                            .font(.caption2.weight(.bold)).foregroundStyle(.tertiary)
                            .rotationEffect(.degrees(shut ? -90 : 0))
                        Spacer()
                    }
                    .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .accessibilityValue(shut ? "Folded" : "Open")
                if title == "Done", !machines.isDemo {
                    Button("Remove all") { removingDone = items }
                        .font(.caption.weight(.semibold))
                        .buttonStyle(.borderless)
                        .tint(.red)
                }
            }
            .plainRow(top: 16, bottom: 6)
            .confirmationDialog(
                "Remove \(removingDone.count) done sessions?",
                isPresented: Binding(get: { title == "Done" && !removingDone.isEmpty },
                                     set: { if !$0 { removingDone = [] } }),
                titleVisibility: .visible
            ) {
                Button("Remove all", role: .destructive) {
                    let done = removingDone
                    removingDone = []
                    withAnimation(.snappy) {
                        for s in done { machines.connection(for: s.id).stopSharing(s.id) }
                    }
                }
                Button("Cancel", role: .cancel) { removingDone = [] }
            } message: {
                Text("They stop being shared and leave this list, as with Remove on one.")
            }
            if !shut { cards(items, families: families) }
        }
    }

    /// Each session, with its helpers, as a card of its own.
    /// `arranging`: your own order, where a session's top line can be dragged
    /// up or down (its helpers go with it).
    @ViewBuilder
    private func cards(_ items: [SessionSummary], families: SessionFamilies? = nil, arranging: Bool = false) -> some View {
        let families = families ?? SessionFamilies(items)
        let activity = families.activity(items)
        let lines = SessionLine.lines(items, families: families, open: openHelpers, shut: shutHelpers)
        ForEach(Array(lines.enumerated()), id: \.element.id) { i, line in
            let first = line.startsCard, last = i == lines.count - 1 || lines[i + 1].startsCard
            #if targetEnvironment(macCatalyst)
            let gap: CGFloat = first && i > 0 ? 8 : 0
            #else
            let gap: CGFloat = first && i > 0 ? 10 : 0
            #endif
            Group {
                switch line {
                case .session(let s, let parent):
                    row(s, under: parent, helpers: families.helpers(of: s.id).map(\.agent),
                        first: first, last: last, gap: gap,
                        familyUpdatedMs: parent == nil ? activity[families.rootID(for: s.id)] : nil)
                case .more(let parent, let hidden): moreRow(parent, hidden, last: last)
                case .less(let parent): lessRow(parent, last: last)
                }
            }
            .moveDisabled(!arranging || SessionLine.top(line) == nil)
        }
        .onMove(perform: arranging ? { from, to in
            guard let i = from.first, let id = SessionLine.top(lines[i]) else { return }
            // Above the first session at or after where it was dropped; else last.
            let below = lines[to...].lazy.compactMap(SessionLine.top).first { $0 != id }
            withAnimation(.snappy) {
                if let below { order.move(id, before: below) } else { order.moveToBottom(id) }
            }
        } : nil)
    }

    /// "6 more helpers": a session's older helpers, folded under its newest two.
    @ViewBuilder
    private func moreRow(_ parent: String, _ hidden: Int, last: Bool) -> some View {
        #if targetEnvironment(macCatalyst)
        if isMacSidebar {
            Button {
                withAnimation(Theme.Motion.snappy) { _ = openHelpers.insert(parent) }
            } label: {
                HStack(spacing: 5) {
                    Image(systemName: "chevron.down").font(.caption2.weight(.semibold))
                    Text("\(hidden) more \(hidden == 1 ? "helper" : "helpers")")
                }
                .font(.caption).foregroundStyle(Theme.textSecondary)
                .padding(.leading, 36).padding(.trailing, 10).padding(.vertical, 5)
                .frame(maxWidth: .infinity, alignment: .leading)
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .macHoverHighlight(cornerRadius: 6)
            .plainRow(top: 1, bottom: 1)
        } else {
            cardMoreRow(parent, hidden, last: last)
        }
        #else
        cardMoreRow(parent, hidden, last: last)
        #endif
    }

    private func cardMoreRow(_ parent: String, _ hidden: Int, last: Bool) -> some View {
        VStack(alignment: .leading, spacing: 0) {
            Divider().overlay(Theme.hairline).padding(.leading, 28)
            Button {
                withAnimation(Theme.Motion.snappy) { _ = openHelpers.insert(parent) }
            } label: {
                HStack(spacing: 6) {
                    Text("\(hidden) more \(hidden == 1 ? "helper" : "helpers")")
                    Image(systemName: "chevron.down").font(.caption2.weight(.semibold))
                }
                .font(.footnote).foregroundStyle(Theme.textSecondary)
                .padding(.leading, 28).padding(.trailing, Theme.Spacing.lg)
                .frame(maxWidth: .infinity, minHeight: 40, alignment: .leading)
                .contentShape(Rectangle())
            }
            .buttonStyle(RowPressStyle())
        }
        .rowBlock(first: false, last: last)
    }

    /// Hides or shows all the helpers under a session.
    private func helperToggle(_ id: String, count: Int) -> some View {
        let shut = shutHelpers.contains(id)
        return Button {
            withAnimation(.snappy) {
                if shut { shownHelpers.insert(id) } else { shownHelpers.remove(id) }
            }
        } label: {
            HStack(spacing: 3) {
                if shut { Text("\(count)").font(.caption2.weight(.semibold)).monospacedDigit() }
                Image(systemName: "chevron.down").font(.caption2.weight(.bold))
                    .rotationEffect(.degrees(shut ? -90 : 0))
            }
            .foregroundStyle(.tertiary)
            .frame(minWidth: 36, minHeight: 50)
            .padding(.trailing, 4)
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityLabel(shut ? "Show \(count) \(count == 1 ? "helper" : "helpers")"
                                 : "Hide \(count == 1 ? "helper" : "helpers")")
    }

    /// Folds a session's older helpers away again.
    @ViewBuilder
    private func lessRow(_ parent: String, last: Bool) -> some View {
        #if targetEnvironment(macCatalyst)
        if isMacSidebar {
            Button {
                withAnimation(Theme.Motion.snappy) { _ = openHelpers.remove(parent) }
            } label: {
                HStack(spacing: 5) {
                    Image(systemName: "chevron.up").font(.caption2.weight(.semibold))
                    Text("Show fewer")
                }
                .font(.caption).foregroundStyle(Theme.textSecondary)
                .padding(.leading, 36).padding(.trailing, 10).padding(.vertical, 5)
                .frame(maxWidth: .infinity, alignment: .leading)
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .macHoverHighlight(cornerRadius: 6)
            .plainRow(top: 1, bottom: 1)
        } else {
            cardLessRow(parent, last: last)
        }
        #else
        cardLessRow(parent, last: last)
        #endif
    }

    private func cardLessRow(_ parent: String, last: Bool) -> some View {
        VStack(alignment: .leading, spacing: 0) {
            Divider().overlay(Theme.hairline).padding(.leading, 28)
            Button {
                withAnimation(Theme.Motion.snappy) { _ = openHelpers.remove(parent) }
            } label: {
                HStack(spacing: 6) {
                    Text("Show fewer")
                    Image(systemName: "chevron.up").font(.caption2.weight(.semibold))
                }
                .font(.footnote).foregroundStyle(Theme.textSecondary)
                .padding(.leading, 28).padding(.trailing, Theme.Spacing.lg)
                .frame(maxWidth: .infinity, minHeight: 40, alignment: .leading)
                .contentShape(Rectangle())
            }
            .buttonStyle(RowPressStyle())
        }
        .rowBlock(first: false, last: last)
    }

    /// The approval to show on `s`'s card: its own, else a helper's.
    private func approval(for s: SessionSummary, helper: SessionSummary?,
                          in connection: DaemonConnection) -> (SessionSummary, PermissionItem)? {
        for who in [s.status == .needsApproval ? s : nil, helper].compactMap({ $0 }) {
            if let tl = connection.existingTimeline(for: who.id), tl.isLive,
               let p = tl.openPermissions.last { return (who, p) }
        }
        return nil
    }

    /// One line a session: native source-list row on the Mac, rounded card on iPhone/iPad.
    @ViewBuilder
    private func row(_ s: SessionSummary, under parent: SessionSummary?, helpers: [AgentKind],
                     first: Bool, last: Bool, gap: CGFloat, familyUpdatedMs: Int64?) -> some View {
        #if targetEnvironment(macCatalyst)
        if isMacSidebar {
            macSourceRow(s, under: parent, helpers: helpers, familyUpdatedMs: familyUpdatedMs)
        } else {
            card(s, under: parent, helpers: helpers, first: first, last: last, gap: gap,
                 familyUpdatedMs: familyUpdatedMs)
        }
        #else
        card(s, under: parent, helpers: helpers, first: first, last: last, gap: gap,
             familyUpdatedMs: familyUpdatedMs)
        #endif
    }

    #if targetEnvironment(macCatalyst)
    private func macSourceRow(_ s: SessionSummary, under parent: SessionSummary?, helpers: [AgentKind],
                              familyUpdatedMs: Int64?) -> some View {
        let connection = owner(s.id)
        let helpersShut = shutHelpers.contains(s.id)
        let helperNeedsApproval = parent == nil && connection.helperAsking(s.id) != nil
        return MacSidebarSessionRow(
            session: s,
            helping: parent != nil,
            machine: machines.machineName(of: s.id),
            helperCount: helpers.count,
            helpersShut: helpersShut,
            helperNeedsApproval: helperNeedsApproval,
            familyUpdatedMs: familyUpdatedMs,
            navigation: sidebarNavigation,
            onOpen: { show(s.id) },
            onToggleHelpers: helpers.isEmpty ? nil : {
                withAnimation(Theme.Motion.snappy) {
                    if helpersShut { shownHelpers.insert(s.id) } else { shownHelpers.remove(s.id) }
                }
            }
        )
        .listRowInsets(EdgeInsets(top: 1.5, leading: 8, bottom: 1.5, trailing: 8))
        .listRowBackground(Color.clear)
        .listRowSeparator(.hidden)
        .contextMenu {
            Button { show(s.id) } label: { Label("Open", systemImage: "arrow.up.forward.app") }
            Button { renaming = s } label: { Label("Rename…", systemImage: "pencil") }
            PinProjectButton(path: s.cwd, connection: connection)
            if let cwd = s.cwd, MacDesktopActions.localFolderExists(cwd) {
                Divider()
                Button { MacDesktopActions.openInFinder(cwd) } label: {
                    Label("Open Folder in Finder", systemImage: "folder")
                }
                Button { MacDesktopActions.openInTerminal(cwd) } label: {
                    Label("Open Folder in Terminal", systemImage: "terminal")
                }
            }
            if !machines.isDemo && order.mode == .fixed, parent == nil {
                Divider()
                Button { withAnimation(.snappy) { order.moveToTop(s.id) } } label: {
                    Label("Move to Top", systemImage: "arrow.up.to.line")
                }
                Button { withAnimation(.snappy) { order.moveToBottom(s.id) } } label: {
                    Label("Move to Bottom", systemImage: "arrow.down.to.line")
                }
            }
            Divider()
            if s.canEnd {
                Button(role: .destructive) { ending = s } label: {
                    Label("End Session", systemImage: "stop.circle")
                }
            }
            Button(role: .destructive) { connection.stopSharing(s.id) } label: {
                Label(s.status == .done ? "Remove" : "Stop Sharing", systemImage: "eye.slash")
            }
        }
    }
    #endif

    private func card(_ s: SessionSummary, under parent: SessionSummary?, helpers: [AgentKind],
                      first: Bool, last: Bool, gap: CGFloat, familyUpdatedMs: Int64?) -> some View {
        let connection = owner(s.id)
        let asker = s.helperOf.flatMap { connection.session($0) }
        let askingHelper = parent == nil ? connection.helperAsking(s.id) : nil
        let helpersShut = shutHelpers.contains(s.id)
        return VStack(alignment: .leading, spacing: 0) {
            if !first { Divider().overlay(Theme.hairline).padding(.leading, 28) }
            Group {
                if parent != nil {
                    Button { show(s.id) } label: {
                        SessionCard(session: s, helping: true, machine: machines.machineName(of: s.id))
                    }
                    .buttonStyle(RowPressStyle())
                    .accessibilityHint(asker.map { "Helping \($0.agent.displayName) in \($0.repoName)" } ?? "")
                } else {
                    SessionCard(
                        session: s,
                        helping: false,
                        machine: machines.machineName(of: s.id),
                        helpers: helpers,
                        familyUpdatedMs: familyUpdatedMs,
                        helpersShut: helpersShut,
                        onOpen: { show(s.id) },
                        onToggleHelpers: {
                            withAnimation(Theme.Motion.snappy) {
                                if helpersShut { shownHelpers.insert(s.id) } else { shownHelpers.remove(s.id) }
                            }
                        }
                    )
                }
            }
            .background {
                // The Mac's open session, marked in the list beside it.
                #if targetEnvironment(macCatalyst)
                SidebarSelectionHighlight(navigation: sidebarNavigation, session: s.id)
                #endif
            }
            #if !targetEnvironment(macCatalyst)
            .modifier(LookZoom(id: s.id, namespace: zoomSpace, destination: false))
            #endif
            // A helper's question goes on its lead's card, right in front of you
            // (its own row, often folded away, only says Approve).
            if parent == nil, let (who, permission) = approval(for: s, helper: askingHelper, in: connection) {
                Divider()
                    .overlay(Theme.hairline)
                    .padding(.horizontal, Theme.Spacing.lg)
                VStack(alignment: .leading, spacing: Theme.Spacing.sm) {
                    if who.id != s.id { HelperAsks(helper: who) }
                    if permission.isQuestion,
                       let question = AgentQuestion.all(in: permission.tool.input).first {
                        Button { show(who.id) } label: {
                            Label(question.question, systemImage: "questionmark.bubble")
                                .font(.subheadline)
                        }
                        .buttonStyle(.plain)
                    } else {
                        SessionQuickApproval(session: who.id, cwd: who.cwd, permission: permission)
                            .environment(connection)
                    }
                }
                .id(permission.request)
                .padding(.horizontal, Theme.Spacing.lg)
                .padding(.top, Theme.Spacing.md)
                .padding(.bottom, Theme.Spacing.lg)
            }
        }
        .rowBlock(
            first: first,
            last: last,
            gap: gap,
            accentBar: s.status == .needsApproval || askingHelper != nil
                ? Theme.attention : (s.status == .error ? Theme.error : nil)
        )
        .swipeActions(edge: .trailing) {
            Button(s.status == .done ? "Remove" : "Stop sharing", role: .destructive) {
                connection.stopSharing(s.id)
            }
            .tint(.red)
            if s.canEnd {
                Button("End") { ending = s }.tint(.orange)
            }
        }
        .swipeActions(edge: .leading) {
            Button("Rename") { renaming = s }.tint(.blue)
        }
        .contextMenu {
            if !machines.isDemo && order.mode == .fixed, parent == nil {
                Button { withAnimation(.snappy) { order.moveToTop(s.id) } } label: {
                    Label("Move to top", systemImage: "arrow.up.to.line")
                }
                Button { withAnimation(.snappy) { order.moveToBottom(s.id) } } label: {
                    Label("Move to bottom", systemImage: "arrow.down.to.line")
                }
                Divider()
            }
            Button { renaming = s } label: { Label("Rename…", systemImage: "pencil") }
            PinProjectButton(path: s.cwd, connection: connection)
            if s.canEnd {
                Button(role: .destructive) { ending = s } label: {
                    Label("End session", systemImage: "stop.circle")
                }
            }
            Button(role: .destructive) { connection.stopSharing(s.id) } label: {
                Label(s.status == .done ? "Remove" : "Stop sharing", systemImage: "eye.slash")
            }
        }
    }
}

#if targetEnvironment(macCatalyst)
/// The row background observes selection independently of the session list.
@Observable
private final class SidebarNavigation {
    var path: [String] = [] {
        didSet {
            if selected != path.first { selected = path.first }
        }
    }

    private(set) var selected: String?
}

/// Keep navigation changes in the detail column and the row highlight.
private struct CatalystSessionDetail: View {
    @Environment(Machines.self) private var machines
    let navigation: SidebarNavigation

    var body: some View {
        NavigationStack(path: Binding(get: { Array(navigation.path.dropFirst()) },
                                      set: { navigation.path = Array(navigation.path.prefix(1)) + $0 })) {
            if let id = navigation.selected {
                // The crew swaps in place, sliding the way the strip reads; anyone
                // else opens on top as before.
                let elsewhere = { (to: String) in navigation.path = HelperNavigation.go(to: to, in: navigation.path) }
                // Kept across a change of selection within one machine's folder, so
                // going to another agent there glides instead of rebuilding.
                let conn = machines.connection(for: id)
                FamilyHost(start: id, elsewhere: elsewhere, onShow: { navigation.path = [$0] })
                    .id("\(ObjectIdentifier(conn).hashValue)|\(conn.session(id)?.cwd ?? id)")
                    .environment(conn)
                    .navigationDestination(for: String.self) { id in
                        FamilyHost(start: id, elsewhere: elsewhere).environment(machines.connection(for: id))
                    }
            } else {
                ContentUnavailableView {
                    Label { Text("No session open") } icon: { SailingBoat(width: 130) }
                } description: {
                    Text("Choose one on the left.")
                }
                .background { MacWindowConfigurator(title: "Styrman", subtitle: "") }
            }
        }
    }
}

/// Native Mac source-list row: compact, rounded accent-tint selection highlight,
/// hover highlight, coloured status dot + short label, and indented helpers with
/// a leading disclosure triangle.
#if targetEnvironment(macCatalyst)
/// A sidebar row that isn't a session (Inbox, Command, Pipeline), as Mail lists
/// its mailboxes: symbol, name, a count at the trailing edge.
private struct MacSidebarPlace: View {
    let title: String
    let symbol: String
    var badge = 0
    let action: () -> Void

    var body: some View {
        Button(action: action) {
            HStack(spacing: 8) {
                Image(systemName: symbol)
                    .foregroundStyle(Theme.textSecondary)
                    .frame(width: 24)
                Text(title).foregroundStyle(Theme.textPrimary)
                Spacer(minLength: 4)
                if badge > 0 {
                    Text("\(badge)")
                        .font(.caption.weight(.semibold)).monospacedDigit()
                        .foregroundStyle(Theme.onSolid)
                        .padding(.horizontal, 6).padding(.vertical, 1)
                        .background(Theme.attention, in: Capsule())
                }
            }
            .font(.body)
            .padding(.horizontal, 10).padding(.vertical, 5)
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .macHoverHighlight(cornerRadius: 6)
    }
}
#endif

private struct MacSidebarSessionRow: View {
    let session: SessionSummary
    let helping: Bool
    let machine: String?
    let helperCount: Int
    let helpersShut: Bool
    let helperNeedsApproval: Bool
    let familyUpdatedMs: Int64?
    let navigation: SidebarNavigation
    let onOpen: () -> Void
    let onToggleHelpers: (() -> Void)?

    @Environment(\.colorScheme) private var scheme
    @State private var hovering = false

    private var isSelected: Bool { navigation.selected == session.id }
    private var isDone: Bool { session.status == .done }
    private var needsApproval: Bool { session.status == .needsApproval || helperNeedsApproval }

    private var dotColor: Color {
        if needsApproval { return Theme.attention }
        switch session.status {
        case .error: return Theme.error
        case .working: return Theme.live
        case .needsApproval: return Theme.attention
        case .waiting, .done, .unknown: return Theme.textSecondary.opacity(0.45)
        }
    }

    private var statusText: String {
        if needsApproval { return "Needs approval" }
        switch session.status {
        case .working: return session.activity?.isEmpty == false ? session.activity! : "Working"
        case .error: return "Error"
        case .waiting: return "Answered"
        case .done: return "Done"
        case .needsApproval: return "Needs approval"
        case .unknown: return "—"
        }
    }

    private var heading: String {
        session.name ?? session.repoName
    }

    var body: some View {
        let shape = RoundedRectangle(cornerRadius: 8, style: .continuous)
        HStack(spacing: 6) {
            if helping {
                Spacer().frame(width: 24)
            } else if helperCount > 0, let onToggleHelpers {
                Button(action: onToggleHelpers) {
                    Image(systemName: "chevron.right")
                        .font(.system(size: Theme.fixed(10), weight: .semibold))
                        .foregroundStyle(Theme.textSecondary)
                        .rotationEffect(.degrees(helpersShut ? 0 : 90))
                        .frame(width: 14, height: 24)
                        .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .help(helpersShut ? "Show \(helperCount) \(helperCount == 1 ? "helper" : "helpers")"
                                  : "Hide \(helperCount) \(helperCount == 1 ? "helper" : "helpers")")
            } else {
                Spacer().frame(width: 14)
            }

            Button(action: onOpen) {
                HStack(alignment: .center, spacing: 8) {
                    AgentSquareAvatar(
                        agent: session.agent,
                        size: helping ? 20 : 24,
                        radius: helping ? 5 : 6
                    )
                    .opacity(isDone ? 0.65 : 1)

                    VStack(alignment: .leading, spacing: 2) {
                        HStack(alignment: .firstTextBaseline, spacing: 5) {
                            Text(heading)
                                .font(helping ? .footnote.weight(.medium) : .callout.weight(.medium))
                                .systemLabel()
                                .foregroundStyle(isDone ? Theme.textSecondary : Theme.textPrimary)
                                .lineLimit(1)
                                .truncationMode(.tail)
                            if session.editOverlap { EditOverlapBadge() }
                            if let machine {
                                Text(machine)
                                    .font(.caption2)
                                    .foregroundStyle(Theme.textSecondary)
                                    .lineLimit(1)
                            }
                            Spacer(minLength: 4)
                            let updated = familyUpdatedMs.map { Date(timeIntervalSince1970: Double($0) / 1000) } ?? session.updated
                            TimelineView(.periodic(from: updated, by: 60)) { context in
                                Text(SessionCard.ago(updated, now: context.date))
                                    .font(.caption2)
                                    .monospacedDigit()
                                    .foregroundStyle(isSelected ? Theme.textPrimary.opacity(0.65) : Theme.textSecondary.opacity(0.75))
                                    .lineLimit(1)
                                    .fixedSize()
                            }
                        }

                        HStack(spacing: 5) {
                            Circle()
                                .fill(dotColor)
                                .frame(width: 6, height: 6)
                            Text(statusText)
                                .font(.caption)
                                .foregroundStyle(needsApproval ? Theme.attention : (session.status == .error ? Theme.error : Theme.textSecondary))
                                .lineLimit(1)
                                .truncationMode(.tail)
                            if !helping, helperCount > 0, helpersShut {
                                Text("· \(helperCount) \(helperCount == 1 ? "helper" : "helpers")")
                                    .font(.caption2)
                                    .foregroundStyle(isSelected ? Theme.textPrimary.opacity(0.65) : Theme.textSecondary.opacity(0.8))
                                    .lineLimit(1)
                            }
                        }
                    }
                }
                .frame(maxWidth: .infinity, alignment: .leading)
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
        }
        .padding(.horizontal, 8)
        .padding(.vertical, helping ? 5 : 6)
        .background {
            if isSelected {
                shape.fill(Color.accentColor.opacity(scheme == .dark ? 0.24 : 0.16))
            } else if hovering {
                shape.fill(Theme.textPrimary.opacity(0.06))
            }
        }
        .onHover { hovering = $0 }
        .contentShape(shape)
    }
}

private struct SidebarSelectionHighlight: View {
    let navigation: SidebarNavigation
    let session: String

    var body: some View {
        if navigation.selected == session {
            let shape = RoundedRectangle(cornerRadius: Theme.Radius.card, style: .continuous)
            shape.fill(Theme.pressed ?? Theme.bubble)
                .overlay(alignment: .leading) {
                    Rectangle().fill(Theme.tokens == nil ? Theme.textPrimary : Theme.accent).frame(width: 2)
                }
                .clipShape(shape)
        }
    }
}
#endif

/// "Codex asks", over a helper's approval shown on its lead's card.
struct HelperAsks: View {
    let helper: SessionSummary

    var body: some View {
        HStack(spacing: 6) {
            AgentSquareAvatar(agent: helper.agent, size: 20, radius: 6)
            Text("\(helper.agent.displayName) asks")
                .font(.footnote.weight(.semibold))
                .foregroundStyle(Theme.attention)
            Image(systemName: "hand.raised.fill")
                .font(.caption2)
                .foregroundStyle(Theme.attention)
        }
        .accessibilityElement(children: .combine)
    }
}

struct SessionQuickApproval: View {
    @Environment(DaemonConnection.self) private var connection
    let session: String
    var cwd: String?
    let permission: PermissionItem
    @State private var answering = false
    @State private var showWorkspaceRule = false

    var body: some View {
        if let allow = permission.options.first(where: { $0.kind == .allowOnce }) {
            VStack(alignment: .leading, spacing: Theme.Spacing.sm) {
                if let diffs = connection.existingTimeline(for: session)?.diffs(for: permission) {
                    DiffPreview(diffs: diffs, cwd: cwd, maxLines: 6)
                } else if permission.tool.kind == .execute {
                    Text(displayTitle(permission.tool, cwd: cwd))
                        .font(.system(.footnote, design: .monospaced))
                        .foregroundStyle(Theme.textPrimary)
                        .fixedSize(horizontal: false, vertical: true)
                        .textSelection(.enabled)
                        .padding(10)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .background(Theme.codeFill, in: RoundedRectangle(cornerRadius: Theme.Radius.control, style: .continuous))
                } else {
                    Text(displayTitle(permission.tool, cwd: cwd))
                        .font(.callout.weight(.medium))
                        .foregroundStyle(Theme.textPrimary)
                        .fixedSize(horizontal: false, vertical: true)
                        .textSelection(.enabled)
                }
                if let reason = permission.reason, !reason.isEmpty {
                    Text(reason).font(.footnote).foregroundStyle(Theme.textSecondary)
                }
                let deny = permission.options.first(where: { $0.kind == .rejectOnce })
                let rest = permission.options.filter { $0.id != allow.id && $0.id != deny?.id }
                let teamWorkspace = connection.canManageWorkspaceRules(for: cwd) ? connection.workspace(for: cwd) : nil
                if connection.isApproverOnlyForCurrentUser(tool: permission.tool, cwd: cwd) {
                    Label("Waiting for an approver", systemImage: "lock.shield")
                        .font(.footnote.weight(.medium))
                        .foregroundStyle(Theme.textSecondary)
                } else {
                    // In a narrow column (the Mac's sidebar) or large Dynamic Type, fall back to
                    // icon-only buttons so labels never squeeze into vertical slivers.
                    ViewThatFits(in: .horizontal) {
                        approvalButtons(allow: allow, deny: deny, rest: rest, teamWorkspace: teamWorkspace, compact: false)
                        approvalButtons(allow: allow, deny: deny, rest: rest, teamWorkspace: teamWorkspace, compact: true)
                    }
                    .disabled(answering || connection.state != .connected)
                }
            }
            .frame(maxWidth: .infinity, alignment: .leading)
            .waitingSheet(isPresented: $showWorkspaceRule) {
                if let ws = connection.workspace(for: cwd) {
                    let cmd = ["command", "CommandLine", "Command"].compactMap { permission.tool.input[$0]?.string }.first
                    AlwaysAllowWorkspaceSheet(workspace: ws, tool: permission.tool, command: cmd) { toolKind, prefix in
                        answer(allow)
                        _ = try await connection.submitAdminRequest(.addWorkspaceRule(
                            workspace: ws.id,
                            toolKind: toolKind,
                            prefix: prefix,
                            level: .autoAllow,
                            allowShellChaining: false
                        ))
                    }
                }
            }
        }
    }

    private func approvalButtons(allow: PermissionOption, deny: PermissionOption?, rest: [PermissionOption],
                                 teamWorkspace: TeamWorkspace?, compact: Bool) -> some View {
        let theme = Theme.selected
        return HStack(spacing: Theme.Spacing.sm) {
            Button { answer(allow) } label: {
                if theme.isCode && !compact {
                    Text(theme.approvalLabel("Allow once", allow: true)).fixedSize()
                } else {
                    Label("Allow once", systemImage: "checkmark")
                        .labelStyle(compact ? AnyLabelStyle.iconOnly : .titleAndIcon)
                        .fixedSize()
                }
            }
            .buttonStyle(StyrmanPrimaryButtonStyle())
            .accessibilityLabel(theme.approvalLabel("Allow once", allow: true))
            if let deny {
                Button(role: .destructive) { answer(deny) } label: {
                    if theme.isCode && !compact {
                        Text(theme.approvalLabel("Deny", allow: false)).fixedSize()
                    } else {
                        Label("Deny", systemImage: "xmark")
                            .labelStyle(compact ? AnyLabelStyle.iconOnly : .titleAndIcon)
                            .fixedSize()
                    }
                }
                .buttonStyle(StyrmanDestructiveButtonStyle())
                .accessibilityLabel(theme.approvalLabel("Deny", allow: false))
            }
            if !rest.isEmpty || teamWorkspace != nil {
                Menu {
                    if let ws = teamWorkspace {
                        Button {
                            showWorkspaceRule = true
                        } label: {
                            Label("Always allow in \(ws.name)…", systemImage: "checkmark.shield")
                        }
                        if !rest.isEmpty { Divider() }
                    }
                    ForEach(rest) { opt in
                        Button(opt.label, role: (opt.kind == .rejectOnce || opt.kind == .rejectAlways) ? .destructive : nil) {
                            answer(opt)
                        }
                    }
                } label: {
                    Image(systemName: "ellipsis")
                        .font(.subheadline.weight(.medium))
                        .foregroundStyle(Theme.textPrimary)
                        .frame(minWidth: 44, minHeight: 44)
                        .background(Theme.bubble, in: RoundedRectangle(cornerRadius: Theme.Radius.control, style: .continuous))
                }
                .accessibilityLabel("More approval options")
            }
            if answering { ProgressView().controlSize(.small) }
        }
    }

    private func answer(_ option: PermissionOption) {
        guard connection.state == .connected else { return }
        // Over the open connection, whichever way it reaches the Mac (Tailscale or
        // the local network); the card goes when the Mac reports the answer.
        answering = connection.resolvePermission(session: session, request: permission.request, option: option.id,
                                                 failed: { answering = false })
        if answering {
            Task {
                try? await Task.sleep(for: .seconds(10))
                answering = false
            }
        }
    }
}

private extension View {
    /// A list row without the list's chrome: no separator, no background, our own insets.
    func plainRow(top: CGFloat = 4, bottom: CGFloat = 4) -> some View {
        listRowSeparator(.hidden)
            .listRowBackground(Color.clear)
            .listRowInsets(EdgeInsets(top: top, leading: 16, bottom: bottom, trailing: 16))
    }
}

/// A faint wash of the helm's red at the top, over the grouped background.
private struct HomeBackground: View {
    var body: some View {
        ZStack(alignment: .top) {
            Theme.canvas
        }
        .ignoresSafeArea()
    }
}

/// The machines and their connections, quietly, under the title.
private struct SummaryHeader: View {
    @Environment(Machines.self) private var machines

    var body: some View {
        HStack(spacing: 14) {
            ForEach(machines.all, id: \.credentials?.deviceId) { c in
                HStack(spacing: 7) {
                    ConnectionDot().environment(c)
                    Text(c.host.isEmpty ? "Your Mac" : c.host)
                        .font(.footnote.weight(.medium)).foregroundStyle(.secondary).lineLimit(1)
                }
                .accessibilityElement(children: .combine)
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }
}

/// One machine of several has been unreachable for a while.
private struct OfflineRow: View {
    @Environment(DaemonConnection.self) private var connection
    var body: some View {
        HStack(spacing: 8) {
            if case .connecting = connection.state {
                ProgressView().controlSize(.small)
            } else {
                Image(systemName: "wifi.slash")
            }
            Text("\(connection.host) is offline").lineLimit(1)
            Spacer(minLength: 4)
            Button("Retry") { connection.retryNow() }.buttonStyle(.borderless)
        }
        .font(.footnote.weight(.medium)).foregroundStyle(.secondary)
        .padding(.horizontal, 14).padding(.vertical, 9)
        .background(Theme.surface, in: RoundedRectangle(cornerRadius: 14, style: .continuous))
    }
}

/// Green when connected; amber while (re)connecting; grey after a while offline.
private struct ConnectionDot: View {
    @Environment(DaemonConnection.self) private var connection
    var body: some View {
        let look = Theme.tokens != nil || Experiments.themedStatusColors
        let color: Color = connection.state == .connected ? (look ? Theme.live : .green)
            : connection.troubled ? (look ? Theme.textSecondary : .gray) : (look ? Theme.attention : .orange)
        Circle().fill(color).frame(width: 8, height: 8)
            .overlay(Circle().stroke(color.opacity(0.35), lineWidth: 4))
            .animation(.easeOut(duration: 0.3), value: color)
            .accessibilityLabel(connection.state == .connected ? "Connected" : "Not connected")
    }
}

private struct SectionTitle: View {
    let title: String
    let count: Int
    var body: some View {
        HStack(spacing: 6) {
            Text(title).font(Theme.font(.sectionTitle, classic: .footnote.weight(.semibold))).foregroundStyle(Theme.textSecondary)
            Text("\(count)").font(Theme.font(.sectionTitle, classic: .footnote)).monospacedDigit().foregroundStyle(.tertiary)
        }
    }
}

extension View {
    /// A row of a section's shared rounded block.
    /// `gap`: clear space above the block, between one card and the next.
    func rowBlock(first: Bool, last: Bool, gap: CGFloat = 0, accentBar: Color? = nil) -> some View {
        let shape = UnevenRoundedRectangle(
            topLeadingRadius: first ? Theme.Radius.card : 0,
            bottomLeadingRadius: last ? Theme.Radius.card : 0,
            bottomTrailingRadius: last ? Theme.Radius.card : 0,
            topTrailingRadius: first ? Theme.Radius.card : 0,
            style: .continuous
        )
        return frame(maxWidth: .infinity, alignment: .leading)
            .background(
                shape
                    .fill(Theme.cardFill(tint: accentBar))
                    .overlay(shape.strokeBorder(Theme.cardBorder, lineWidth: 1))
                    .overlay(alignment: .leading) {
                        // A look with tokens tints the whole block instead.
                        if let accentBar, Theme.tokens == nil {
                            Rectangle().fill(accentBar).frame(width: 3)
                        }
                    }
                    .clipShape(shape)
            )
            .padding(.top, gap)
            .listRowSeparator(.hidden)
            .listRowInsets(EdgeInsets(top: 0, leading: Theme.Spacing.lg, bottom: 0, trailing: Theme.Spacing.lg))
            .listRowBackground(Color.clear)
    }
}

/// A line of a section: a session (a helper under the session it helps, when
/// that's listed here too), or the fold over a session's older helpers.
enum SessionLine: Identifiable, Equatable {
    case session(SessionSummary, parent: SessionSummary?)
    case more(parent: String, hidden: Int)
    /// Under a session's unfolded helpers: fold them again.
    case less(parent: String)

    /// The session a line starts, if it's a session's top line (not a helper's).
    static func top(_ line: SessionLine) -> String? {
        if case .session(let s, nil) = line { s.id } else { nil }
    }

    var id: String {
        switch self {
        case .session(let s, _): s.id
        case .more(let p, _): "more-\(p)"
        case .less(let p): "less-\(p)"
        }
    }

    /// Shown helpers a session keeps unfolded.
    static let helpersShown = 2

    static func == (a: SessionLine, b: SessionLine) -> Bool { a.id == b.id }

    /// A session that isn't drawn under another: it begins a card.
    var startsCard: Bool {
        if case .session(_, nil) = self { return true }
        return false
    }

    /// The helpers listed with a session, for its hide/show toggle.
    static func helpers(of id: String, in items: [SessionSummary]) -> Int {
        items.filter { $0.helperOf == id && $0.id != id }.count
    }

    /// `open`: sessions whose older helpers are unfolded; `shut`: sessions whose
    /// helpers are all hidden.
    static func lines(_ items: [SessionSummary], open: Set<String>, shut: Set<String> = []) -> [SessionLine] {
        lines(items, families: SessionFamilies(items), open: open, shut: shut)
    }

    static func lines(_ items: [SessionSummary], families: SessionFamilies,
                      open: Set<String>, shut: Set<String>) -> [SessionLine] {
        var drawn = Set<String>()
        var out: [SessionLine] = []
        func add(_ t: SessionSummary) {
            drawn.insert(t.id)
            let helpers = families.helpers(of: t.id).filter { !drawn.contains($0.id) }
            // Hidden or folded helpers count as drawn: they're behind the toggle or "N more".
            drawn.formUnion(helpers.map(\.id))
            if shut.contains(t.id) {
                out.append(.session(t, parent: nil))
                return
            }
            let many = helpers.count > helpersShown + 1
            let fold = many && !open.contains(t.id)
            let shown = fold ? Array(helpers.prefix(helpersShown)) : helpers
            out += [.session(t, parent: nil)] + shown.map { .session($0, parent: t) }
                + (fold ? [.more(parent: t.id, hidden: helpers.count - shown.count)]
                        : many ? [.less(parent: t.id)] : [])
        }
        for t in items where t.helperOf.map({ !families.contains($0) }) ?? true { add(t) }
        // A helper's helper (A asks B, B asks C) or two that asked each other: no
        // top to hang under, so each stands on its own rather than vanishing.
        for t in items where !drawn.contains(t.id) { add(t) }
        return out
    }
}

/// Where a session is listed. A session and its helpers are one card, so they're
/// listed together, in the first section (in the list's order: working, needs you,
/// done) any of them is in; but an approval anyone on the card waits for puts it
/// under Needs attention, so it's never buried. A helper that has answered waits
/// for the agent that asked it, not for you. A helper whose agent is gone stands
/// on its own.
/// A row greys a little under your finger.
/// A look with `zoomIntoConversation`: the session's row grows into its conversation
/// and shrinks back (the phone). Classic, and a look without it: nothing is added.
private struct LookZoom: ViewModifier {
    let id: String
    let namespace: Namespace.ID
    let destination: Bool

    @ViewBuilder
    func body(content: Content) -> some View {
        if Theme.tokens?.zoomIntoConversation == true {
            if destination {
                content.navigationTransition(.zoom(sourceID: id, in: namespace))
            } else {
                content.matchedTransitionSource(id: id, in: namespace)
            }
        } else {
            content
        }
    }
}

private struct RowPressStyle: ButtonStyle {
    func makeBody(configuration: Configuration) -> some View {
        configuration.label
            .background(configuration.isPressed ? (Theme.pressed ?? Color.primary.opacity(0.06)) : Color.primary.opacity(0))
    }
}

/// Compact status pill for bold session cards: Working (WorkingHelm + sailing word),
/// Needs approval / Needs you (amber), Error (red), or Done (plain secondary text).
struct SessionStatusPill: View {
    let status: SessionStatus
    let agent: AgentKind
    var activity: String? = nil
    var resting: Bool = false
    @Environment(\.colorScheme) private var scheme

    var body: some View {
        if Theme.selected.isCode {
            HStack(spacing: 4) {
                // The same turning wheel Standard shows, whatever the agent is doing
                // (thinking, writing or running a command).
                if status == .working {
                    WorkingHelm(color: Theme.color(for: agent)).frame(width: 15, height: 15)
                }
                StatusChip(status: status)
            }
        } else {
            standardPill
        }
    }

    @ViewBuilder private var standardPill: some View {
        let tint = Theme.color(for: agent)
        switch status {
        case .working:
            HStack(spacing: 5) {
                WorkingHelm(color: tint)
                    .frame(width: 15, height: 15)
                Text(Seaway.label(activity))
                    .lineLimit(1)
            }
            .font(Theme.font(.meta, classic: .caption.weight(.medium)))
            // A look with tokens: plain words beside the helm, so only what needs you is a pill.
            .foregroundStyle(Theme.tokens == nil ? Theme.textPrimary : Theme.textSecondary)
            .padding(.horizontal, Theme.tokens == nil ? 8 : 0)
            .padding(.vertical, 4)
            .background(Theme.tokens == nil ? Theme.bubble : Color.clear, in: Capsule())
        case .needsApproval:
            HStack(spacing: 4) {
                Image(systemName: "hand.raised.fill")
                    .font(.caption2.weight(.medium))
                // Short where it's narrow (the Mac's sidebar), never cut to "…".
                ViewThatFits(in: .horizontal) {
                    Text("Needs approval").lineLimit(1).fixedSize()
                    Text("Approve").lineLimit(1).fixedSize()
                }
            }
            .font(.caption.weight(.semibold))
            .foregroundStyle(Theme.attention)
            .padding(.horizontal, 8)
            .padding(.vertical, 4)
            .background(Theme.attention.opacity(scheme == .dark ? 0.20 : 0.14), in: Capsule())
        case .waiting where !resting:
            // Answered, your turn: quiet, so amber stays for what's blocked on you.
            Text("Answered")
                .font(.caption.weight(.medium))
                .foregroundStyle(Theme.textSecondary)
                .lineLimit(1)
        case .error:
            HStack(spacing: 4) {
                Image(systemName: "exclamationmark.circle.fill")
                    .font(.caption2.weight(.medium))
                ViewThatFits(in: .horizontal) {
                    Text("Stopped with an error").lineLimit(1).fixedSize()
                    Text("Error").lineLimit(1).fixedSize()
                }
            }
            .font(.caption.weight(.semibold))
            .foregroundStyle(Theme.error)
            .padding(.horizontal, 8)
            .padding(.vertical, 4)
            .background(Theme.error.opacity(scheme == .dark ? 0.22 : 0.14), in: Capsule())
        case .done:
            Text("Done")
                .font(.caption.weight(.medium))
                .foregroundStyle(Theme.textSecondary)
                .lineLimit(1)
        default:
            Text(resting ? "Waiting" : Theme.label(for: status))
                .font(.caption.weight(.medium))
                .foregroundStyle(Theme.textSecondary)
                .lineLimit(1)
        }
    }
}

/// Overlapping circular helper avatars (max 3 + optional "+N") that toggle showing
/// a lead session's helpers inside its card.
private struct HelperAvatarToggle: View {
    let agents: [AgentKind]
    let shut: Bool
    let showOverflow: Bool
    let action: () -> Void
    @Environment(\.colorScheme) private var scheme
    @ScaledMetric(relativeTo: .caption) private var circleSize: CGFloat = 22

    var body: some View {
        #if targetEnvironment(macCatalyst)
        // The Mac's sidebar is narrow: two faces and "+n", so the name keeps its room.
        let shown = Array(agents.prefix(2))
        #else
        let shown = Array(agents.prefix(3))
        #endif
        let extra = agents.count - shown.count
        let d = min(circleSize, 28)
        Button(action: action) {
            HStack(spacing: 4) {
                HStack(spacing: -6) {
                    ForEach(Array(shown.enumerated()), id: \.offset) { idx, agent in
                        let c = Theme.color(for: agent)
                        Image(systemName: Theme.symbol(for: agent))
                            .font(.caption2.weight(.semibold))
                            .foregroundStyle(c)
                            .frame(width: d, height: d)
                            .background(c.opacity(scheme == .dark ? 0.28 : 0.18), in: Circle())
                            .background(Theme.surface, in: Circle())
                            .overlay(Circle().strokeBorder(Theme.surface, lineWidth: 1.5))
                            .zIndex(Double(shown.count - idx))
                    }
                }
                if showOverflow, extra > 0 {
                    Text("+\(extra)")
                        .font(.caption2.weight(.semibold)).monospacedDigit()
                        .foregroundStyle(Theme.textSecondary)
                }
                Image(systemName: "chevron.down")
                    .font(.caption2.weight(.semibold))
                    .foregroundStyle(.tertiary)
                    .rotationEffect(.degrees(shut ? -90 : 0))
            }
            .padding(.horizontal, 6)
            .padding(.vertical, 4)
            .frame(minHeight: 34)
            .background(shut ? Color.clear : Theme.bubble, in: Capsule())
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityLabel(shut ? "Show \(agents.count) \(agents.count == 1 ? "helper" : "helpers")"
                                 : "Hide \(agents.count) \(agents.count == 1 ? "helper" : "helpers")")
    }
}

/// A session as a bold card: rounded-square avatar, bold title, 2-line snippet,
/// status pill + time meta row, and overlapping helper avatars on the right.
struct SessionCard: View {
    let session: SessionSummary
    var helping = false
    /// The machine it's on, when there's more than one.
    var machine: String? = nil
    var helpers: [AgentKind] = []
    var familyUpdatedMs: Int64? = nil
    var helpersShut: Bool = true
    var onOpen: (() -> Void)? = nil
    var onToggleHelpers: (() -> Void)? = nil

    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    private var tint: Color { Theme.color(for: session.agent) }
    private var isDone: Bool { session.status == .done }

    var body: some View {
        Group {
            if helping {
                helperBody
            } else {
                leadBody
            }
        }
        .animation(reduceMotion ? nil : Theme.Motion.snappy, value: session.status)
    }

    private var title: some View {
        HStack(spacing: 5) {
            Text(heading)
                .font(Theme.font(.rowTitle, classic: .headline.weight(.semibold)))
                .systemLabel()
                .foregroundStyle(isDone ? Theme.textSecondary : Theme.textPrimary)
                .lineLimit(1)
            if session.ownBranch != nil {
                Image(systemName: "arrow.triangle.branch")
                    .font(.caption)
                    .foregroundStyle(Theme.textSecondary)
                    .accessibilityLabel("Own branch")
            }
            if session.editOverlap { EditOverlapBadge() }
        }
    }

    private func machineTag(_ machine: String) -> some View {
        Text(machine)
            .font(.caption2.weight(.medium))
            .foregroundStyle(Theme.textSecondary)
            .lineLimit(1)
            .padding(.horizontal, 6).padding(.vertical, 2)
            .background(Theme.bubble, in: Capsule())
            .accessibilityLabel("on \(machine)")
    }

    /// The phone's rows are taller in a look with tokens; the Mac's sidebar stays compact.
    private static var leadMinHeight: CGFloat {
        #if targetEnvironment(macCatalyst)
        return 44
        #else
        return Theme.tokens?.rowMinHeight ?? 44
        #endif
    }

    private var leadBody: some View {
        #if targetEnvironment(macCatalyst)
        let avatarSize: CGFloat = 32
        let avatarRadius: CGFloat = 9
        let padH: CGFloat = 12
        let padV: CGFloat = 8
        #else
        let avatarSize: CGFloat = Theme.tokens == nil ? 36 : 40
        let avatarRadius: CGFloat = Theme.tokens == nil ? 10 : 12
        let padH: CGFloat = Theme.tokens == nil ? 14 : Theme.Spacing.lg
        let padV: CGFloat = Theme.tokens == nil ? 10 : Theme.Spacing.md
        #endif
        // Avatar, then the name with the status line under it: two compact lines.
        return HStack(alignment: .center, spacing: Theme.Spacing.md) {
            Button { onOpen?() } label: {
                AgentSquareAvatar(agent: session.agent, size: avatarSize, radius: avatarRadius)
                    .opacity(isDone ? 0.72 : 1)
            }
            .buttonStyle(.plain)
            .accessibilityHidden(true)

            VStack(alignment: .leading, spacing: 4) {
                Button { onOpen?() } label: {
                        HStack(alignment: .firstTextBaseline, spacing: 6) {
                            // The name first: the machine's tag shows only whole, when
                            // there's room for it beside the whole name ("C…" said nothing
                            // and cut the name to "st…").
                            ViewThatFits(in: .horizontal) {
                                HStack(alignment: .firstTextBaseline, spacing: 6) {
                                    title.fixedSize()
                                    if let machine { machineTag(machine).fixedSize() }
                                }
                                title.fixedSize()
                                title
                            }
                            if session.worker {
                                Label("Worker", systemImage: "checklist")
                                    .labelStyle(.iconOnly)
                                    .font(.caption2.weight(.medium))
                                    .foregroundStyle(Theme.textSecondary)
                                    .padding(.horizontal, 5).padding(.vertical, 2)
                                    .background(Theme.bubble, in: Capsule())
                                    .accessibilityLabel("Pipeline worker")
                            }
                            Spacer(minLength: 0)
                        }
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .accessibilityElement(children: .combine)
                .accessibilityValue(Theme.label(for: session.status))

                metaRow
            }
            // Helpers at the card's edge, so the card stays two lines however long
            // the status is.
            if !helpers.isEmpty, let onToggleHelpers {
                HelperAvatarToggle(agents: helpers, shut: helpersShut, showOverflow: true, action: onToggleHelpers)
                    .fixedSize()
            }
        }
        .padding(.horizontal, padH)
        .padding(.vertical, padV)
        .frame(maxWidth: .infinity, minHeight: Self.leadMinHeight, alignment: .leading)
        // Anywhere else on the card opens it too (the helpers' avatars toggle them).
        .contentShape(Rectangle())
        .onTapGesture { onOpen?() }
    }

    @ViewBuilder
    private var metaRow: some View {
        Button { onOpen?() } label: {
            // Narrow (the Mac's sidebar): the time goes first; the status is cut
            // short only when even it alone doesn't fit (a long working step).
            ViewThatFits(in: .horizontal) {
                HStack(spacing: 6) {
                    pill.fixedSize()
                    Text("·")
                        .font(.caption)
                        .foregroundStyle(.tertiary)
                    time.fixedSize()
                }
                pill.fixedSize()
                pill
            }
            .frame(maxWidth: .infinity, alignment: .leading)
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
    }

    private var pill: some View {
        SessionStatusPill(
            status: session.status,
            agent: session.agent,
            activity: session.activity,
            resting: session.isResting
        )
    }

    private var helperBody: some View {
        HStack(spacing: 10) {
            AgentSquareAvatar(agent: session.agent, size: 28, radius: 8)
            Text(heading)
                .font(.subheadline.weight(.medium))
                .systemLabel()
                .foregroundStyle(Theme.textPrimary)
                .lineLimit(1)
            if let about, !about.isEmpty {
                Text(about)
                    .font(.caption)
                    .foregroundStyle(Theme.textSecondary)
                    .lineLimit(1)
            }
            Spacer(minLength: 6)
            helperTrailing
        }
        .padding(.leading, 28)
        .padding(.trailing, Theme.Spacing.lg)
        .padding(.vertical, 10)
        .frame(minHeight: 44)
        .contentShape(Rectangle())
        .accessibilityElement(children: .combine)
        .accessibilityValue(Theme.label(for: session.status))
        .accessibilityAddTraits(.isButton)
    }

    @ViewBuilder private var helperTrailing: some View {
        switch session.status {
        case .working:
            HStack(spacing: 4) {
                WorkingHelm(color: tint).frame(width: 15, height: 15)
                time
            }
        case .needsApproval:
            HStack(spacing: 4) {
                Image(systemName: "hand.raised.fill").font(.caption2.weight(.medium)).foregroundStyle(Theme.attention)
                time
            }
        case .error:
            HStack(spacing: 4) {
                Image(systemName: "exclamationmark.circle.fill").font(.caption2.weight(.medium)).foregroundStyle(Theme.error)
                time
            }
        default:
            time
        }
    }

    /// The name you gave it, else its folder.
    private var heading: String { session.name ?? session.repoName }

    /// What it's about: its title (first message), else what it last did (a
    /// helper's title is only the ask's envelope). Plain, so bold in one title
    /// doesn't stand out.
    private var about: String? {
        (Self.topic(session.title) ?? Self.topic(session.activity))
            .map(Self.plain).flatMap { $0 == heading ? nil : $0 }
    }

    /// Markdown as its words: "**NOT YET.** `x`" → "NOT YET. x".
    static func plain(_ s: String) -> String {
        let raw = balanced(s)
        guard let a = try? AttributedString(markdown: raw, options: .init(interpretedSyntax: .inlineOnlyPreservingWhitespace))
        else { return raw }
        return String(a.characters)
    }

    private var time: some View {
        let updated = familyUpdatedMs.map { Date(timeIntervalSince1970: Double($0) / 1000) } ?? session.updated
        return TimelineView(.periodic(from: updated, by: 60)) { context in
            Text(Self.ago(updated, now: context.date))
                .font(Theme.font(.micro, classic: .caption)).monospacedDigit().foregroundStyle(Theme.textSecondary)
                .lineLimit(1).fixedSize()
        }
    }

    /// A title fit for one line. A helper's first message is the ask, wrapped:
    /// "Message from Claude (reCORD), sent through Styrman:\n\n<the question>…";
    /// its topic is the question.
    static func topic(_ title: String?) -> String? {
        guard var t = title?.trimmingCharacters(in: .whitespacesAndNewlines), !t.isEmpty else { return nil }
        if t.hasPrefix("Message from "), let r = t.range(of: "sent through Styrman:") {
            t = String(t[r.upperBound...])
            if let tail = t.range(of: "(Reply as you normally would") { t = String(t[..<tail.lowerBound]) }
            t = t.trimmingCharacters(in: .whitespacesAndNewlines)
        }
        t = t.replacingOccurrences(of: #"\s+"#, with: " ", options: .regularExpression)
        return t.isEmpty ? nil : t
    }

    /// A line cut out of a reply can hold half of a bold pair ("NOT YET.**"):
    /// then drop the markers rather than show them.
    static func balanced(_ s: String) -> String {
        s.components(separatedBy: "**").count % 2 == 0 ? s.replacingOccurrences(of: "**", with: "") : s
    }

    /// "now", "4m", "22h", "3d": short, as a chat list has it.
    static func ago(_ date: Date, now: Date = .now) -> String {
        let s = max(0, Int(now.timeIntervalSince(date)))
        switch s {
        case ..<60: return "now"
        case ..<3600: return "\(s / 60)m"
        case ..<86_400: return "\(s / 3600)h"
        case ..<(86_400 * 7): return "\(s / 86_400)d"
        default: return "\(s / (86_400 * 7))w"
        }
    }

}

/// The agent's avatar; while it works, a ring in its colour turns around it.
struct WorkingAvatar: View {
    let agent: AgentKind
    let working: Bool
    var size: CGFloat = 40
    var body: some View {
        let c = Theme.color(for: agent)
        AgentAvatar(agent: agent, size: size)
            .overlay {
                if working {
                    // Turned by the clock: a repeating animation would also replay
                    // whatever else changed as it started (the row's size).
                    TimelineView(.animation) { ctx in
                        Circle()
                            .trim(from: 0, to: 0.28)
                            .stroke(c, style: StrokeStyle(lineWidth: 2.5, lineCap: .round))
                            .padding(-4)
                            .rotationEffect(.degrees(ctx.date.timeIntervalSinceReferenceDate.truncatingRemainder(dividingBy: 1.4) / 1.4 * 360))
                    }
                }
            }
            .padding(working ? 4 : 0)
            .frame(width: size + 8, height: size + 8)
    }
}

/// Shown only when the connection has been down for a while.
struct ConnectionPill: View {
    @Environment(DaemonConnection.self) private var connection
    var body: some View {
        HStack(spacing: 8) {
            if case .connecting = connection.state {
                ProgressView().controlSize(.small)
            } else {
                Image(systemName: "wifi.slash")
            }
            Text(text).lineLimit(1)
            Button("Retry now") { connection.retryNow() }.buttonStyle(.borderless)
        }
        .font(.footnote.weight(.medium))
        .padding(.horizontal, 14).padding(.vertical, 9)
        .background(Theme.surface, in: Capsule())
        .overlay(Capsule().strokeBorder(Theme.hairline, lineWidth: 1))
    }

    private var text: String {
        switch connection.state {
        case .offline(let why): "\(why). Retrying…"
        default: "Reconnecting to \(connection.host)…"
        }
    }
}

private struct UnpairedCard: View {
    @Environment(DaemonConnection.self) private var connection
    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            Label("This phone is no longer paired with \(connection.host).", systemImage: "lock.slash")
                .font(.subheadline.weight(.medium))
            Button("Pair again") { connection.forget() }.buttonStyle(.borderedProminent)
        }
        .padding(Theme.Spacing.md)
        .frame(maxWidth: .infinity, alignment: .leading)
        .styrmanCard(accentBar: Theme.error)
    }
}

/// What the wheel in the corner opens: what this is, which version, where to read more.
struct AboutView: View {
    @Environment(DaemonConnection.self) private var connection
    @Environment(\.dismiss) private var dismiss

    private var version: String {
        let info = Bundle.main.infoDictionary
        let v = info?["CFBundleShortVersionString"] as? String ?? "?"
        let b = info?["CFBundleVersion"] as? String ?? "?"
        return "\(v) (\(b))"
    }

    var body: some View {
        NavigationStack {
            Form {
                Section {
                    VStack(spacing: 10) {
                        WheelMark(size: 72)
                        Text("Styrman").font(.title2.weight(.semibold))
                        Text("A remote control for your coding agents. Follow Claude Code, Codex and Antigravity, answer their questions and send them work, from your phone.")
                            .font(.subheadline)
                            .foregroundStyle(.secondary)
                            .multilineTextAlignment(.center)
                    }
                    .frame(maxWidth: .infinity)
                    .padding(.vertical, 8)
                    .listRowBackground(Color.clear)
                }
                Section {
                    LabeledContent("Version", value: version)
                    if !connection.host.isEmpty {
                        LabeledContent("Mac", value: connection.host)
                    }
                }
                Section {
                    Link(destination: URL(string: "https://getstyrman.app")!) {
                        Label("getstyrman.app", systemImage: "globe")
                    }
                    Link(destination: URL(string: "https://github.com/christoffermattssonlangseth/styrman")!) {
                        Label("Source code on GitHub", systemImage: "chevron.left.forwardslash.chevron.right")
                    }
                }
            }
            .navigationTitle("About")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar { ToolbarItem(placement: .confirmationAction) { Button("Done") { dismiss() } } }
        }
        .presentationDetents([.medium, .large])
    }
}

/// Read-aloud settings: auto-read, and which voice each agent speaks with.
struct VoiceSettings: View {
    @State private var speaker = Speaker.shared
    @AppStorage(WalkMode.voiceApprovalKey) private var walkVoiceApproval = false
    @AppStorage(InboxWalk.key) private var walkInbox = false
    @State private var choices: [AgentKind: String] = [:]
    @State private var voices: [AVSpeechSynthesisVoice] = []
    @State private var macOn = MacVoice.on
    @State private var macChoices: [AgentKind: String] = [:]
    @Environment(\.scenePhase) private var scenePhase

    private var macReady: Bool { speaker.macStatus?.ready == true }
    private var usesMac: Bool { macReady && macOn }

    var body: some View {
        Section {
            // On the first row, not the Section: a Section's modifiers go to every row,
            // so scrolling would reload and ask the Mac again for each one.
            Toggle("Read replies aloud", isOn: $speaker.autoRead)
                .onAppear {
                    reload()
                    Task { await speaker.refreshMac() }
                }
                // Back from iOS Settings after downloading a voice.
                .onChange(of: scenePhase) { _, phase in
                    if phase == .active {
                        VoiceChoice.forgetVoices()
                        reload()
                    }
                }
            Toggle(isOn: $walkVoiceApproval) {
                VStack(alignment: .leading, spacing: 2) {
                    Text("Approve by voice in Walk mode")
                    Text("Approvals allow once. Walk mode reads your choice back. Say “cancel” to abort.")
                        .font(.caption).foregroundStyle(.secondary)
                }
            }
            Toggle(isOn: $walkInbox) {
                VStack(alignment: .leading, spacing: 2) {
                    Text("Walk mode in the Inbox")
                    Text("Reads the cards that need you aloud, one by one. Say approve, deny, a number, next, repeat or stop walking.")
                        .font(.caption).foregroundStyle(.secondary)
                }
            }
            if macReady {
                Toggle(isOn: Binding(get: { macOn }, set: { macOn = $0; MacVoice.on = $0 })) {
                    VStack(alignment: .leading, spacing: 2) {
                        Text("Natural voices from your Mac")
                        Text("Kokoro, open source, made on your Mac").font(.caption).foregroundStyle(.secondary)
                    }
                }
            }
            ForEach(VoiceChoice.agents, id: \.self) { agent in
                HStack {
                    AgentBadge(agent: agent)
                    if usesMac {
                        Picker("Voice", selection: macBinding(agent)) {
                            ForEach(speaker.macStatus?.voices ?? []) { v in
                                Text(v.label).tag(v.id)
                            }
                        }
                        .labelsHidden()
                    } else {
                        Picker("Voice", selection: binding(agent)) {
                            Text(automaticLabel(agent)).tag("")
                            ForEach(voices, id: \.identifier) { v in
                                Text(label(v)).tag(v.identifier)
                            }
                        }
                        .labelsHidden()
                    }
                    Spacer()
                    Button {
                        speaker.preview(agent)
                    } label: {
                        Image(systemName: speaker.speakingId == "preview-\(agent.rawValue)" ? "stop.circle" : "play.circle")
                            .font(.title3)
                    }
                    .buttonStyle(.borderless)
                    .tint(Theme.color(for: agent))
                    .accessibilityLabel("Preview \(agent.displayName)'s voice")
                }
            }
            if usesMac, let error = speaker.macError {
                Label("Last time the Mac couldn't read it, so this iPhone did: \(error)", systemImage: "exclamationmark.triangle")
                    .font(.footnote)
                    .foregroundStyle(.secondary)
            }
            if speaker.macStatus?.ready == false {
                Label {
                    Text("For much more natural voices, run `styr voice setup` on your Mac. They're made there, with the open-source Kokoro model.")
                } icon: {
                    Image(systemName: "sparkles")
                }
                .font(.footnote)
            } else if !usesMac, !VoiceChoice.hasPremiumVoice {
                Label {
                    Text("For the most natural sound, download a **Premium** voice or two: iOS Settings › Accessibility › Read & Speak › Voices › English. Styrman picks them up automatically.")
                } icon: {
                    Image(systemName: "sparkles")
                }
                .font(.footnote)
            }
        } header: {
            Text("Voice")
        } footer: {
            Text(usesMac
                 ? "Each agent reads its replies in its own voice, made on your Mac; nothing goes elsewhere. Replies that aren't in English, or when the Mac can't be reached, are read by this iPhone. Dictation happens on this iPhone."
                 : "Each agent reads its replies in its own voice. Dictation and speech happen on this iPhone.")
        }
    }

    private func reload() {
        voices = VoiceChoice.available()
        for a in VoiceChoice.agents { choices[a] = VoiceChoice.chosen(a) ?? "" }
    }

    private func macBinding(_ agent: AgentKind) -> Binding<String> {
        Binding(
            get: { macChoices[agent] ?? MacVoice.voice(for: agent) },
            set: { id in
                macChoices[agent] = id
                MacVoice.choose(id, for: agent)
                speaker.preview(agent)
            }
        )
    }

    private func automaticLabel(_ agent: AgentKind) -> String {
        guard VoiceChoice.chosen(agent) == nil || choices[agent] == "",
              let v = VoiceChoice.voice(for: agent) else { return "Automatic" }
        return "Automatic (\(label(v)))"
    }

    private func binding(_ agent: AgentKind) -> Binding<String> {
        Binding(
            get: { choices[agent] ?? "" },
            set: { id in
                choices[agent] = id
                VoiceChoice.choose(id.isEmpty ? nil : id, for: agent)
                speaker.preview(agent)
            }
        )
    }

    private func label(_ v: AVSpeechSynthesisVoice) -> String {
        let q: String = switch v.quality {
        case .premium: " · Premium"
        case .enhanced: " · Enhanced"
        default: ""
        }
        return "\(v.name)\(q)"
    }
}

enum EndSessionText {
    /// What ending does, for the confirmation.
    static func message(_ s: SessionSummary?) -> String {
        let agent = s?.agent.displayName ?? "The agent"
        return "\(agent) quits on your Mac, as if you pressed Ctrl+C in its terminal. If it was started from this phone, its cmux tab closes too."
    }
}
/// "Rename…": an alert with the session's name to edit. Empty gives it its own
/// title back. The name shows on every phone and on its cmux tab.
struct RenameSession: ViewModifier {
    @Environment(Machines.self) private var machines
    @Binding var session: SessionSummary?
    @State private var text = ""

    func body(content: Content) -> some View {
        content.alert("Rename session", isPresented: Binding(get: { session != nil }, set: { if !$0 { session = nil } }),
                      presenting: session) { s in
            TextField(s.repoName, text: $text)
                .textInputAutocapitalization(.sentences)
            Button("Save") { machines.connection(for: s.id).rename(s.id, to: text) }
            if s.name != nil {
                Button("Clear name", role: .destructive) { machines.connection(for: s.id).rename(s.id, to: "") }
            }
            Button("Cancel", role: .cancel) {}
        } message: { _ in
            Text("Shown here and on its tab on the Mac.")
        }
        .onChange(of: session?.id) { _, _ in text = session?.name ?? "" }
    }
}

extension View {
    func renameSession(_ session: Binding<SessionSummary?>) -> some View {
        modifier(RenameSession(session: session))
    }
}

#if targetEnvironment(macCatalyst)
/// Lets you drag the Mac's sidebar wider or narrower (SwiftUI alone gives it a
/// fixed width there), and remembers where you left it.
struct SidebarWidth: UIViewControllerRepresentable {
    private static let key = "sidebarWidth"
    static var saved: CGFloat {
        let w = UserDefaults.standard.double(forKey: key)
        return w >= 240 && w <= 440 ? w : 280
    }

    func makeUIViewController(context: Context) -> Probe { Probe() }
    func updateUIViewController(_ probe: Probe, context: Context) {}

    /// Sits behind the sidebar's list, so its width is the sidebar's.
    final class Probe: UIViewController {
        private var set = false

        override func viewDidAppear(_ animated: Bool) {
            super.viewDidAppear(animated)
            guard let split = splitViewController, !set else { return }
            set = true
            split.minimumPrimaryColumnWidth = 240
            split.maximumPrimaryColumnWidth = 440
            split.preferredPrimaryColumnWidth = SidebarWidth.saved
        }

        override func viewDidLayoutSubviews() {
            super.viewDidLayoutSubviews()
            // Keep the width you drag to.
            let w = view.bounds.width
            if set, w >= 240, w <= 440, abs(w - SidebarWidth.saved) >= 1 {
                UserDefaults.standard.set(Double(w), forKey: SidebarWidth.key)
            }
        }
    }
}
#endif


/// `.iconOnly` or `.titleAndIcon`, picked at run time.
struct AnyLabelStyle: LabelStyle {
    static let iconOnly = AnyLabelStyle(icon: true)
    static let titleAndIcon = AnyLabelStyle(icon: false)
    let icon: Bool
    func makeBody(configuration: Configuration) -> some View {
        if icon { Label(configuration).labelStyle(.iconOnly) } else { Label(configuration).labelStyle(.titleAndIcon) }
    }
}

extension SessionListView {
    /// Session ids in list order, leaving out groups that are folded.
    static func navigationOrder(_ groups: [(String, [SessionSummary])], folded: Set<String>,
                                open: Set<String>, shut: Set<String>) -> [String] {
        groups
            .filter { !folded.contains($0.0) }
            .flatMap { _, items in
                SessionLine.lines(items, open: open, shut: shut).compactMap { line in
                    if case .session(let s, _) = line { s.id } else { nil }
                }
            }
    }
}

// MARK: - Sections of the session list
// Each takes plain values and builds its rows itself, keeping `list`'s type shallow.

private struct LeadSection: View {
    @Environment(Machines.self) private var machines
    let row: LeadRow?
    let selectedRepo: String?
    let open: (String) -> Void
    let pick: (String?) -> Void
    @State private var renaming: SessionSummary? = nil
    @State private var goaling: SessionSummary? = nil

    var body: some View {
        if let row {
            let blocked = machines.connection(for: row.session.id).goalBlocker(for: row.session) != nil
            LeadRowView(row: row, selectedRepo: selectedRepo, open: { open(row.session.id) },
                        pick: pick, rename: { renaming = row.session },
                        goal: blocked ? nil : { goaling = row.session }, openEarlier: open)
                .renameSession($renaming)
                .giveGoal($goaling)
                .swipeActions(edge: .trailing) {
                    if !blocked {
                        Button { goaling = row.session } label: { Label("Give a goal…", systemImage: "target") }
                            .tint(.indigo)
                    }
                }
                .plainRow(top: 4, bottom: 4)
        }
    }
}

/// The Work row, and the Work list it opens (its sheet lives here, not on the
/// list). Hidden while nothing needs you or is under way. Reads `workIndex`
/// here, so a Work update redraws this row only.
private struct WorkSection: View {
    let machines: Machines
    let go: (WorkListTarget) -> Void
    @State private var showList = false
    @State private var pending: WorkListTarget?

    var body: some View {
        let index = machines.workIndex
        // Kept while its list is open, so the sheet doesn't vanish when the last
        // active item finishes.
        if index.shown || showList {
            WorkRowView(index: index) { showList = true }
                .plainRow(top: 2, bottom: 4)
                .sheet(isPresented: $showList, onDismiss: {
                    if let target = pending {
                        pending = nil
                        WorkListTarget.open(target, in: machines, else: go)
                    }
                }) {
                    WorkListView(index: index, connection: { machines.machine($0) }) { target in
                        pending = target
                        showList = false
                    }
                    .environment(machines)
                }
        }
    }
}

private struct ConnectionNoticeRows: View {
    let connections: [DaemonConnection]
    let several: Bool
    let openWorkload: (String) -> Void
    let open: (String) -> Void

    var body: some View {
        ForEach(connections, id: \.credentials?.deviceId) { conn in
            if conn.machine.critical, let id = conn.credentials?.deviceId {
                MachineStrainBanner(host: several ? conn.host : nil) { openWorkload(id) }
                    .plainRow(top: 4, bottom: 4)
            }
            if let report = conn.quietReport {
                QuietCard(report: report, connection: conn, open: open)
                    .plainRow(top: 4, bottom: 4)
            }
            if let report = conn.recoveryReport {
                RecoveryCard(report: report, connection: conn, open: open)
                    .plainRow(top: 4, bottom: 4)
            }
            ForEach(conn.refusedRecalls.filter { conn.session($0.session) == nil }) { recall in
                RefusedRecallRow(recall: recall) { conn.dismissPending(session: recall.session, recall.id) }
                    .plainRow(top: 4, bottom: 4)
            }
            ForEach(conn.usageStarts.filter { $0.state.pending || $0.state == .launching }) { start in
                UsageStartRow(start: start) { conn.decideUsageStart(start.id, choice: $0) }
                    .plainRow(top: 4, bottom: 4)
            }
        }
    }
}

private struct DeckRows: View {
    let shown: [(deck: DeckSummary, connection: DaemonConnection)]
    let several: Bool
    let expanded: Bool
    let toggle: () -> Void
    let hide: (String) -> Void
    let open: ((deck: DeckSummary, connection: DaemonConnection)) -> Void

    var body: some View {
        if shown.count > 1 {
            DeckGroupHeader(
                count: shown.count,
                remaining: shown.reduce(0) { $0 + $1.deck.remaining },
                expanded: expanded,
                toggle: toggle
            )
            .plainRow(top: 4, bottom: 4)
        }
        if shown.count <= 1 || expanded {
            ForEach(shown, id: \.deck.id) { entry in
                DeckSummaryRow(
                    deck: entry.deck,
                    machine: several ? entry.connection.host : nil,
                    connection: entry.connection,
                    visibilityAction: { hide(entry.deck.id) }
                ) {
                    open(entry)
                }
                .swipeActions(edge: .trailing) {
                    Button("Hide", systemImage: "eye.slash") { hide(entry.deck.id) }
                        .tint(.gray)
                }
                .plainRow(top: 4, bottom: 4)
            }
        }
    }
}

private struct MachineNoticeRows: View {
    let connections: [DaemonConnection]
    let several: Bool
    let reauth: (DaemonConnection) -> Void

    var body: some View {
        ForEach(connections, id: \.credentials?.deviceId) { c in
            if c.state == .unauthorized {
                UnpairedCard().environment(c).plainRow()
            } else if c.needsReauth {
                ReauthBanner(connection: c) { reauth(c) }.plainRow()
            } else if several, c.troubled {
                // One machine down: say so here; the others carry on.
                OfflineRow().environment(c).plainRow()
            }
            ForEach(c.warnings, id: \.self) { w in
                Label(several ? "\(c.host): \(w)" : w, systemImage: "exclamationmark.triangle")
                    .font(.footnote).foregroundStyle(.orange).plainRow()
            }
        }
    }
}
