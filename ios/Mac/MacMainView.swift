import AppKit
import SwiftUI

/// Main window of the native macOS Styrman app.
struct MacMainView: View {
    @Environment(\.textSizing) private var textSizing
    @Environment(Machines.self) private var machines
    @Environment(MacAppState.self) private var appState
    /// Offline night runs used by the native window snapshot tests.
    var nightFixture: [NightDetail]?
    @State private var expandedLeads: Set<String> = []
    @State private var showDone = false
    @State private var showMorningBrief = false
    @State private var showJobs = false
    @State private var workloadMachine: WorkloadDestination?
    @State private var showForms = false
    @State private var pushedJob: Machines.RequestedJob?
    @State private var renameText = ""
    @State private var terminal = MacShellTabs()
    @State private var showTerminal = false
    @State private var newSessionAfterTerminal = false
    @State private var startingProject: MachineProject?
    @State private var renamingProject: MachineProject?
    @AppStorage(ProjectFilter.selectionKey) private var selectedProjectKey = ""

    init(nightFixture: [NightDetail]? = nil) {
        self.nightFixture = nightFixture
    }

    private var activeSessionId: String? { appState.selection?.sessionId }
    private var activeConnection: DaemonConnection? {
        activeSessionId.map { machines.connection(for: $0) }
    }
    private var activeSummary: SessionSummary? {
        activeSessionId.flatMap { activeConnection?.session($0) }
    }

    private var selectedProject: MachineProject? {
        guard !selectedProjectKey.isEmpty else { return nil }
        return machines.all.lazy.flatMap { MachineProject.on($0) }.first { $0.id == selectedProjectKey }
    }

    private var waitingCount: Int {
        max(WaitingRequest.all(in: machines).count, machines.sessions.filter { $0.status == .needsApproval || $0.status == .waiting }.count)
            + machines.digestItems.count
            + machines.branchInbox.count + machines.jobInbox.count
            + machines.openTasks.count
    }

    private var windowTitle: String {
        switch appState.selection {
        case .inbox: return "Inbox"
        case .command: return "Command"
        case .pipeline: return "Pipeline"
        case .nights: return "Night runs"
        case .session: return activeSummary.map { $0.name ?? $0.repoName } ?? "Styrman"
        case nil: return "Styrman"
        }
    }

    private var windowSubtitle: String {
        guard case .session = appState.selection, let s = activeSummary else { return "" }
        var parts: [String] = []
        if s.name != nil { parts.append(s.repoName) }
        if let host = activeConnection?.host, !host.isEmpty { parts.append(host) }
        parts.append(Theme.label(for: s.status))
        return parts.joined(separator: " · ")
    }

    var body: some View {
        @Bindable var state = appState
        NavigationSplitView(columnVisibility: $state.columnVisibility) {
            sidebar
                .navigationSplitViewColumnWidth(min: 220, ideal: 260, max: 380)
        } detail: {
            detail
        }
        .inspector(isPresented: $state.showInspector) {
            if let id = activeSessionId, let conn = activeConnection {
                MacInspectorView(sessionId: id)
                    .environment(conn)
                    .inspectorColumnWidth(min: 240, ideal: 280, max: 360)
            } else {
                ContentUnavailableView(
                    "No Session Selected",
                    systemImage: "sidebar.trailing",
                    description: Text("Select a session to inspect running tasks, helpers, and its goal brief.")
                )
            }
        }
        .safeAreaInset(edge: .bottom, spacing: 0) {
            WaitingBar(showingSession: activeSessionId, review: { item in
                machines.request(item.session.id, on: item.connection)
            }, inbox: { appState.selection = .inbox })
        }
        .navigationTitle(windowTitle)
        .navigationSubtitle(windowSubtitle)
        .toolbar { mainToolbar }
        .onChange(of: appState.selection, initial: true) { _, sel in
            if sel != .nights { appState.nightPath = NavigationPath() }
            machines.activeSessionId = sel?.sessionId
            if let id = sel?.sessionId, appState.familyPath.last != id {
                appState.familyPath = [id]
            } else if sel?.sessionId == nil {
                appState.familyPath = []
            }
        }
        .onChange(of: machines.requestedSession, initial: true) { _, id in
            guard let id else { return }
            appState.selection = .session(id)
            machines.requestedSession = nil
        }
        .onChange(of: machines.requestedInbox) { _, openInbox in
            guard openInbox else { return }
            appState.selection = .inbox
            machines.requestedInbox = false
        }
        .onChange(of: machines.requestedMorningBrief, initial: true) { _, open in
            guard open else { return }
            machines.requestedMorningBrief = false
            showMorningBrief = true
        }
        .onChange(of: machines.requestedJob, initial: true) { _, request in
            guard let request else { return }
            machines.requestedJob = nil
            pushedJob = request
        }
        .waitingSheet(isPresented: $showForms) {
            FormsView { id, connection in
                showForms = false
                machines.request(id, on: connection)
            }
        }
        .waitingSheet(item: $workloadMachine) { destination in
            WorkloadSheet(connection: destination.connection)
        }
        .waitingSheet(isPresented: $showJobs) {
            JobsView { id, connection in
                showJobs = false
                machines.request(id, on: connection)
            }
        }
        .waitingSheet(item: $pushedJob) { request in
            PushedJobSheet(request: request) { id, connection in
                pushedJob = nil
                machines.request(id, on: connection)
            }
        }
        .waitingSheet(isPresented: $showMorningBrief) {
            NavigationStack {
                MorningBriefView(open: { id, connection in
                    showMorningBrief = false
                    machines.request(id, on: connection)
                })
            }
            .frame(minWidth: 460, idealWidth: 560, minHeight: 420, idealHeight: 620)
        }
        .onChange(of: machines.macCommand?.id, initial: true) { previous, current in
            guard let cmd = machines.macCommand?.command,
                  previous != current || cmd == .globalTerminal else { return }
            handleCommand(cmd)
            if cmd == .globalTerminal { machines.macCommand = nil }
        }
        .sheet(isPresented: $showTerminal, onDismiss: {
            if newSessionAfterTerminal {
                newSessionAfterTerminal = false
                appState.showNewSession = true
            }
        }) {
            MacShellSheet(model: terminal, hide: { showTerminal = false }, newSession: {
                newSessionAfterTerminal = true
                showTerminal = false
            })
            .carryingTextSize(textSizing)
        }
        .waitingSheet(isPresented: $state.showNewSession) {
            MacNewSessionSheet()
        }
        .waitingSheet(item: $startingProject) { project in
            MacNewSessionSheet(project: project)
        }
        .renameProject($renamingProject)
        .projectErrors(on: machines.all)
        .waitingSheet(isPresented: $state.showUsage) {
            MacUsageSheet()
                .environment(activeConnection ?? machines.current)
        }
        .waitingSheet(isPresented: $state.showChanges) {
            if let id = activeSessionId, let conn = activeConnection {
                MacChangesSheet(sessionId: id, cwd: activeSummary?.cwd)
                    .environment(conn)
            }
        }
        .waitingSheet(isPresented: $state.showBrief) {
            if let id = activeSessionId, let conn = activeConnection {
                MacBriefSheet(sessionId: id)
                    .environment(conn)
            }
        }
        .alert("Rename Session", isPresented: Binding(
            get: { appState.renaming != nil },
            set: { if !$0 { appState.renaming = nil } }
        ), presenting: appState.renaming) { s in
            TextField("Name", text: $renameText)
            Button("Rename") {
                machines.connection(for: s.id).rename(s.id, to: renameText)
                appState.renaming = nil
            }
            if s.name != nil {
                Button("Clear Name", role: .destructive) {
                    machines.connection(for: s.id).rename(s.id, to: "")
                    appState.renaming = nil
                }
            }
            Button("Cancel", role: .cancel) { appState.renaming = nil }
        } message: { _ in
            Text("Shown in Styrman and on its tab on the Mac.")
        }
        .confirmationDialog("End this session?", isPresented: Binding(
            get: { appState.ending != nil },
            set: { if !$0 { appState.ending = nil } }
        ), titleVisibility: .visible, presenting: appState.ending) { s in
            Button("End Session", role: .destructive) {
                machines.connection(for: s.id).endSession(s.id)
                if appState.selection == .session(s.id) { appState.selection = nil }
                appState.ending = nil
            }
            Button("Cancel", role: .cancel) { appState.ending = nil }
        } message: { s in
            Text("Stops \(s.agent.displayName) in \(s.repoName).")
        }
    }

    // MARK: - Sidebar

    /// The repo picked on the Lead row (nil: all); applies only while that row is shown.
    @State private var leadRepo: String?
    @State private var goalLead: SessionSummary?
    private var activeLeadRepo: String? { machines.leadIndex.row == nil ? nil : leadRepo }
    private func inLeadRepo(_ sessions: [SessionSummary]) -> [SessionSummary] {
        machines.leadIndex.filter(sessions, repo: activeLeadRepo)
    }

    var sidebar: some View {
        @Bindable var state = appState
        // A picked repo replaces the project filter.
        let selected = activeLeadRepo == nil ? selectedProject : nil
        let filter = ProjectFilter(projectID: selected?.project.id)
        return List(selection: $state.selection) {
            Section("Places") {
                Label("Inbox", systemImage: waitingCount > 0 ? "tray.full" : "tray")
                    .tag(MacSelection.inbox)
                    .badge(waitingCount)
                Label("Command", systemImage: "sparkles")
                    .tag(MacSelection.command)
                Label("Pipeline", systemImage: "checklist")
                    .tag(MacSelection.pipeline)
                Label("Night runs", systemImage: "moon.stars")
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .contentShape(Rectangle())
                    // List selection doesn't change when its selected row is clicked again.
                    .simultaneousGesture(TapGesture().onEnded { appState.selectNightRuns() })
                    .tag(MacSelection.nights)
            }

            if let leadRow = machines.leadIndex.row {
                Section {
                    LeadRowView(row: leadRow, selectedRepo: leadRepo, open: {
                        appState.selection = .session(leadRow.session.id)
                    }, pick: { repo in leadRepo = repo }, rename: {
                        renameText = leadRow.session.name ?? ""
                        appState.renaming = leadRow.session
                    }, goal: machines.connection(for: leadRow.session.id).goalBlocker(for: leadRow.session) == nil
                        ? { goalLead = leadRow.session } : nil,
                        openEarlier: { appState.selection = .session($0) })
                    .giveGoal($goalLead)
                }
            }

            // Under the Lead row (or where it would be): what's being worked on.
            // The section reads the Work index itself, so the sidebar doesn't.
            MacWorkSection(machines: machines) { target in
                switch target {
                case .session(_, let id): appState.selection = .session(id) // its Mac is gone
                case .jobs: showJobs = true
                case .nights: appState.selectNightRuns()
                }
            }

            projectSection(selected: selected, filter: filter)

            ForEach(machines.all, id: \.credentials?.deviceId) { conn in
                let activeSessions = inLeadRepo(filter.sessions(in: conn.sessions)).filter { $0.status != .done }
                let pinnedLeadID = machines.leadIndex.row?.session.id
                let leads = activeSessions.filter { $0.helperOf == nil || $0.helperOf == pinnedLeadID }
                Section {
                    if conn.machine.critical, let id = conn.credentials?.deviceId {
                        MachineStrainBanner(host: machines.several ? conn.host : nil) {
                            workloadMachine = machines.workloadDestination(id)
                        }
                    }
                    if let report = conn.quietReport {
                        QuietCard(report: report, connection: conn) { appState.selection = .session($0) }
                    }
                    if let report = conn.recoveryReport {
                        RecoveryCard(report: report, connection: conn) { appState.selection = .session($0) }
                    }
                    ForEach(conn.refusedRecalls.filter { conn.session($0.session) == nil }) { recall in
                        RefusedRecallRow(recall: recall) { conn.dismissPending(session: recall.session, recall.id) }
                    }
                    ForEach(conn.usageStarts.filter { $0.state.pending || $0.state == .launching }) { start in
                        UsageStartRow(start: start) { conn.decideUsageStart(start.id, choice: $0) }
                    }
                    ForEach(leads) { lead in
                        let helpers = activeSessions
                            .filter { $0.helperOf == lead.id }
                            .sorted { $0.createdMs < $1.createdMs }
                        let helperAsking = helpers.contains { $0.status == .needsApproval }
                        if helpers.isEmpty {
                            sidebarSessionRow(lead, in: conn, helperAsking: false)
                                .tag(MacSelection.session(lead.id))
                        } else {
                            DisclosureGroup(
                                isExpanded: Binding(
                                    get: { expandedLeads.contains(lead.id) },
                                    set: { open in
                                        if open { expandedLeads.insert(lead.id) } else { expandedLeads.remove(lead.id) }
                                    }
                                )
                            ) {
                                ForEach(helpers) { helper in
                                    sidebarSessionRow(helper, in: conn, helperAsking: false, isHelper: true)
                                        .tag(MacSelection.session(helper.id))
                                }
                            } label: {
                                sidebarSessionRow(lead, in: conn, helperAsking: helperAsking, helperCount: helpers.count)
                            }
                            .tag(MacSelection.session(lead.id))
                        }
                    }
                } header: {
                    HStack(spacing: 6) {
                        Circle()
                            .fill(conn.state == .connected ? Theme.live : (conn.troubled ? Theme.error : .secondary))
                            .frame(width: 7, height: 7)
                        Text(conn.host.isEmpty ? "Sessions" : conn.host)
                    }
                }
            }

            let doneSessions = inLeadRepo(filter.sessions(in: machines.sessions)).filter { $0.status == .done && $0.helperOf == nil }
            if !doneSessions.isEmpty {
                Section(isExpanded: $showDone) {
                    ForEach(doneSessions) { s in
                        sidebarSessionRow(s, in: machines.connection(for: s.id), helperAsking: false)
                            .tag(MacSelection.session(s.id))
                    }
                } header: {
                    Text("Done (\(doneSessions.count))")
                }
            }
        }
        .listStyle(.sidebar)
        // The picked repo goes when the Lead ends, the repo has no line any more, or a project is picked.
        .onChange(of: machines.leadIndex) { _, index in
            if let repo = leadRepo, index.row?.repos.contains(where: { $0.repo == repo }) != true { leadRepo = nil }
        }
        .onChange(of: selectedProjectKey) { _, _ in leadRepo = nil }
    }

    @ViewBuilder
    private func projectSection(selected: MachineProject?, filter: ProjectFilter) -> some View {
        let groups = machines.all.map { MachineProject.on($0) }.filter { !$0.isEmpty }
        if !groups.isEmpty {
            Section("Projects") {
                projectRow("All", selected: selected == nil) { selectedProjectKey = "" }
                ForEach(groups, id: \.first?.id) { group in
                    if machines.several, let machine = group.first?.connection {
                        Text(machine.host)
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    }
                    ForEach(group) { item in
                        projectRow(item.project.name, selected: selected?.id == item.id) {
                            selectedProjectKey = item.id
                        }
                        .contextMenu {
                            ProjectMenu(item: item, rename: { renamingProject = item },
                                        start: { startingProject = item })
                        }
                    }
                }
                let waiting = selected == nil ? 0 : filter.waitingElsewhere(
                    in: WaitingRequest.all(in: machines).map(\.session)
                )
                if waiting > 0 {
                    Button("\(waiting) waiting elsewhere") { selectedProjectKey = "" }
                        .buttonStyle(.plain)
                        .font(.caption)
                }
            }
        }
    }

    private func projectRow(_ title: String, selected: Bool, action: @escaping () -> Void) -> some View {
        Button(action: action) {
            HStack {
                Label(title, systemImage: selected ? "checkmark.circle.fill" : "folder")
                Spacer()
            }
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityAddTraits(selected ? .isSelected : [])
    }

    private func sidebarSessionRow(
        _ s: SessionSummary,
        in conn: DaemonConnection,
        helperAsking: Bool,
        isHelper: Bool = false,
        helperCount: Int = 0
    ) -> some View {
        let needsApproval = s.status == .needsApproval || helperAsking
        return HStack(spacing: 8) {
            AgentSquareAvatar(agent: s.agent, size: isHelper ? 18 : 22, radius: isHelper ? 4 : 5)
                .opacity(s.status == .done ? 0.65 : 1)
            VStack(alignment: .leading, spacing: 1) {
                HStack(spacing: 4) {
                    Text(s.name ?? s.repoName)
                        .font(isHelper ? .callout : .body.weight(.medium))
                        .lineLimit(1)
                        .truncationMode(.tail)
                    if s.ownBranch != nil {
                        Image(systemName: "arrow.triangle.branch")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                            .accessibilityLabel("Own branch")
                    }
                    if s.editOverlap { EditOverlapBadge() }
                    Spacer(minLength: 4)
                    TimelineView(.periodic(from: s.updated, by: 60)) { ctx in
                        Text(MacHelpers.relativeAge(s.updated, now: ctx.date))
                            .font(.caption2)
                            .monospacedDigit()
                            .foregroundStyle(.secondary)
                    }
                }
                HStack(spacing: 4) {
                    Circle()
                        .fill(MacHelpers.statusDotColor(s.status, helperAsking: helperAsking))
                        .frame(width: 6, height: 6)
                    Text(MacHelpers.statusShortText(s, helperAsking: helperAsking))
                        .font(.caption)
                        .foregroundStyle(needsApproval ? Theme.attention : (s.status == .error ? Theme.error : .secondary))
                        .lineLimit(1)
                        .truncationMode(.tail)
                    if helperCount > 0 && !expandedLeads.contains(s.id) {
                        Text("· \(helperCount)")
                            .font(.caption2)
                            .foregroundStyle(.secondary)
                    }
                }
            }
        }
        .padding(.vertical, 2)
        .badge(needsApproval ? "!" : nil)
        .contextMenu {
            Button("Open") { appState.selection = .session(s.id) }
            Button("Rename…") {
                renameText = s.name ?? ""
                appState.renaming = s
            }
            if conn.state == .connected, conn.notifyRepliesSupported, !conn.isDemo {
                Toggle(isOn: Binding(get: { s.notifyReplies }, set: { on in
                    conn.setNotifyReplies(s.id, on: on)
                })) {
                    Label("Notify on every reply", systemImage: "bell")
                }
            }
            if conn.state == .connected, conn.autoFreshSettingsSupported, !conn.isDemo, s.status != .done {
                let handoff = conn.autoHandoff(for: s)
                Toggle(isOn: Binding(get: { handoff.isOn }, set: { on in
                    conn.setAutoFresh(s.id, enabled: on)
                })) {
                    Label("Hand off when context gets full", systemImage: "arrow.triangle.2.circlepath")
                    Text(handoff.note)
                }
                .disabled(!handoff.canChange)
            }
            PinProjectButton(path: s.cwd, connection: conn)
            if let cwd = s.cwd, MacHelpers.localFolderExists(cwd) {
                Divider()
                Button("Open Folder in Finder") { MacHelpers.openInFinder(cwd) }
                Button("Open Folder in Terminal") { MacHelpers.openInTerminal(cwd) }
            }
            Divider()
            if s.canEnd {
                Button("End Session", role: .destructive) { appState.ending = s }
            }
            Button(s.status == .done ? "Remove" : "Stop Sharing", role: .destructive) {
                conn.stopSharing(s.id)
                if appState.selection == .session(s.id) { appState.selection = nil }
            }
        }
    }

    // MARK: - Detail

    @ViewBuilder
    private var detail: some View {
        switch appState.selection {
        case .inbox:
            MacInboxView()
        case .command:
            MacCommandView()
        case .pipeline:
            MacPipelineView()
        case .nights:
            @Bindable var state = appState
            NightsView(path: $state.nightPath, fixture: nightFixture)
        case .session(let id):
            MacConversationView(sessionId: id)
                .environment(machines.connection(for: id))
                .environment(\.openInFamily) { target in appState.openInFamily(target) }
                .id(id)
        case nil:
            ContentUnavailableView {
                Label { Text("No Session Open") } icon: { WheelMark(size: 48) }
            } description: {
                Text("Select a session from the sidebar, or press ⌘N to start a new one.")
            }
        }
    }

    // MARK: - Unified Toolbar

    @ToolbarContentBuilder
    private var mainToolbar: some ToolbarContent {
        ToolbarItem(placement: .navigation) {
            Button("Jobs", systemImage: "clock.arrow.circlepath") { showJobs = true }
        }
        ToolbarItem(placement: .navigation) {
            Button("Forms", systemImage: "list.bullet.rectangle") { showForms = true }
        }
        ToolbarItem(placement: .navigation) {
            Button {
                showMorningBrief = true
            } label: {
                Label("Morning brief", systemImage: "sun.horizon")
            }
            .help("Morning brief: what your agents did, what waits for you, what broke")
        }
        ToolbarItem(placement: .primaryAction) {
            StartLeadMenu(connection: machines.shortcutConnection, showStartLead: true,
                          newSession: { appState.showNewSession = true }) {
                Label("New Session", systemImage: "plus")
            }
            .help("New Session (⌘N)")
            .disabled(!machines.all.contains { $0.state == .connected })
        }

        if let summary = activeSummary, let conn = activeConnection, let id = activeSessionId {
            ToolbarItemGroup(placement: .primaryAction) {
                if summary.cwd != nil {
                    Button {
                        appState.showChanges = true
                    } label: {
                        Label("Changes", systemImage: "plusminus")
                    }
                    .help("View Changes")
                }

                let others = MacHelpers.otherAgents(for: summary)
                if !others.isEmpty {
                    Menu {
                        ForEach(others, id: \.self) { a in
                            Section(a.displayName) {
                                Button("Second Opinion") {
                                    _ = conn.sendPrompt(session: id, text: MacHelpers.secondOpinionPrompt(a))
                                }
                            }
                        }
                        if summary.cwd != nil {
                            Button("Review Changes") {
                                _ = conn.sendPrompt(session: id, text: MacHelpers.reviewPrompt(session: id))
                            }
                        }
                    } label: {
                        Label("Ask Another Agent", systemImage: "person.2")
                    }
                    .help("Ask another agent")
                }

                Button {
                    appState.showUsage = true
                } label: {
                    Label("Usage", systemImage: "gauge.with.dots.needle.33percent")
                }
                .help("Usage Limits")

                Button {
                    appState.showBrief = true
                } label: {
                    Label("Goal", systemImage: "scope")
                }
                .help("Goal Brief")

                Button {
                    appState.showInspector.toggle()
                } label: {
                    Label("Inspector", systemImage: "sidebar.trailing")
                }
                .help("Toggle Inspector")
            }
        }
    }

    // MARK: - Menu Bar Commands

    private var visibleSessionIds: [String] {
        var ids: [String] = []
        for conn in machines.all {
            let active = conn.sessions.filter { $0.status != .done }
            for lead in active where lead.helperOf == nil {
                ids.append(lead.id)
                if expandedLeads.contains(lead.id) {
                    let helpers = active.filter { $0.helperOf == lead.id }.sorted { $0.createdMs < $1.createdMs }
                    ids.append(contentsOf: helpers.map(\.id))
                }
            }
        }
        if showDone {
            ids.append(contentsOf: machines.sessions.filter { $0.status == .done && $0.helperOf == nil }.map(\.id))
        }
        return ids
    }

    private func openTerminal(global: Bool) {
        let conn = global ? machines.lastTerminalConnection : machines.shortcutConnection
        let folder = global ? TerminalShortcut.folder(session: nil, last: conn.lastTerminalFolder, home: conn.folders?.home) : machines.shortcutFolder
        terminal.open(connection: conn, folder: folder, force: !global && showTerminal && terminal.focused)
        showTerminal = true
    }

    private func handleCommand(_ cmd: Machines.MacCommand) {
        switch cmd {
        case .newSession:
            if showTerminal {
                newSessionAfterTerminal = true
                showTerminal = false
            } else { appState.showNewSession = true }
        case .openTerminal:
            openTerminal(global: false)
        case .globalTerminal:
            openTerminal(global: true)
        case .toggleTerminal:
            if showTerminal { showTerminal = false }
            else { openTerminal(global: false) }
        case .toggleSidebar:
            withAnimation {
                appState.columnVisibility = appState.columnVisibility == .detailOnly ? .all : .detailOnly
            }
        case .showInbox:
            appState.selection = .inbox
        case .showJobs: showJobs = true
        case .showWorkload(let id): workloadMachine = machines.workloadDestination(id)
        case .showUsage:
            appState.showUsage = true
        case .open(let n):
            let ids = visibleSessionIds
            if ids.indices.contains(n - 1) {
                appState.selection = .session(ids[n - 1])
            }
        case .step(let delta):
            let ids = visibleSessionIds
            guard !ids.isEmpty else { return }
            let next = activeSessionId.flatMap { ids.firstIndex(of: $0) }
                .map { min(max($0 + delta, 0), ids.count - 1) } ?? (delta > 0 ? 0 : ids.count - 1)
            appState.selection = .session(ids[next])
        case .approveOpen:
            guard let id = activeSessionId, let conn = activeConnection else { return }
            let tl = conn.timeline(for: id)
            guard let perm = tl.openPermissions.last,
                  !conn.isApproverOnlyForCurrentUser(tool: perm.tool, cwd: activeSummary?.cwd),
                  let allow = perm.options.first(where: { $0.kind == .allowOnce }) ?? perm.options.first(where: { $0.kind.isAllow }) else { return }
            _ = conn.resolvePermission(session: id, request: perm.request, option: allow.id)
        case .denyOpen:
            guard let id = activeSessionId, let conn = activeConnection else { return }
            let tl = conn.timeline(for: id)
            guard let perm = tl.openPermissions.last,
                  !conn.isApproverOnlyForCurrentUser(tool: perm.tool, cwd: activeSummary?.cwd),
                  let deny = perm.options.first(where: { $0.kind == .rejectOnce }) ?? perm.options.first(where: { $0.kind == .rejectAlways }) else { return }
            _ = conn.resolvePermission(session: id, request: perm.request, option: deny.id)
        case .stopActive:
            if let id = activeSessionId, let conn = activeConnection, activeSummary?.hasLiveControls == true {
                conn.interrupt(id)
            }
        case .renameActive:
            if let s = activeSummary {
                renameText = s.name ?? ""
                appState.renaming = s
            }
        case .stopSharingActive:
            if let id = activeSessionId, let conn = activeConnection {
                conn.stopSharing(id)
                appState.selection = nil
            }
        case .openFamily(let index):
            guard let id = activeSessionId, let conn = activeConnection else { return }
            let family = MacHelpers.family(of: id, in: conn.sessions)
            if family.indices.contains(index) {
                appState.selection = .session(family[index])
            }
        case .refresh:
            machines.retryAll()
        }
    }
}

/// The sidebar's Work row and the Work list it opens; hidden while nothing needs
/// you or is under way.
private struct MacWorkSection: View {
    let machines: Machines
    let go: (WorkListTarget) -> Void
    @State private var showList = false
    @State private var pending: WorkListTarget?

    var body: some View {
        let index = machines.workIndex
        if index.shown || showList {
            Section {
                WorkRowView(index: index) { showList = true }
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
                        .frame(minWidth: 460, minHeight: 420)
                    }
            }
        }
    }
}
