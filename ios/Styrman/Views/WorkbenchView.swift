import SwiftUI
import UniformTypeIdentifiers

struct WorkbenchView: View {
    @Environment(Machines.self) private var machines
    @SceneStorage("workbench.tabs") private var savedTabs = ""
    @State private var tabs = WorkbenchTabs()
    @State private var restored = false
    @State private var collapsed: Set<String> = []
    @State private var sidebar = true
    @State private var panel = true
    @State private var panelMode = "Checks"
    #if targetEnvironment(macCatalyst)
    @State private var terminalTabs = ShortcutTerminals()
    #endif
    @State private var palette = false
    @State private var conversationFocusGeneration = 0
    @State private var query = ""
    @State private var sheet: Sheet?
    @State private var workloadMachine: WorkloadDestination?
    @State private var activeTask: ActiveTask?
    @State private var dragging: WorkbenchTab?
    @FocusState private var paletteFocused: Bool
    /// Optional deterministic check output for offline render fixtures.
    var sampleOutput: String? = nil
    var initialTabs: WorkbenchTabs? = nil

    private enum Sheet: String, Identifiable {
        case newSession, settings, inbox, forms, usage, jobs
        var id: String { rawValue }
    }

    private var session: SessionSummary? { tabs.selected.flatMap { owner($0.session).session($0.session) } }
    private func owner(_ id: String) -> DaemonConnection { machines.connection(for: id) }
    private var changes: [FileDiff] {
        guard let id = tabs.selected?.session else { return [] }
        return owner(id).changes[id]?.files ?? []
    }
    private var waiting: [WaitingRequest] { WaitingRequest.all(in: machines) }
    private var errorConnection: DaemonConnection? { machines.all.first { $0.lastError != nil } }
    private var rows: [WorkbenchTree.Row] {
        WorkbenchTree.rows(machines.all.map { c in
            var branches = Dictionary(c.sessionBranches.map { ($0.session, $0.branch) }, uniquingKeysWith: { a, _ in a })
            for (id, change) in c.changes { if let branch = change.branch { branches[id] = branch } }
            let repositories = Dictionary(c.sessionBranches.map { ($0.session, $0.repo) }, uniquingKeysWith: { a, _ in a })
            return .init(id: c.credentials?.deviceId ?? c.host, name: c.host, sessions: c.sessions, branches: branches, repositories: repositories)
        }, collapsed: collapsed)
    }

    var body: some View {
        VStack(spacing: 0) {
            header
            Divider()
            HStack(spacing: 0) {
                if sidebar {
                    explorer.frame(width: 258)
                    Divider()
                }
                VStack(spacing: 0) {
                    tabStrip
                    Divider()
                    editor.frame(maxWidth: .infinity, maxHeight: .infinity)
                    if panel {
                        Divider()
                        bottomPanel.frame(height: 188)
                    }
                }
            }
            Divider()
            statusBar
        }
        .background(Theme.canvas)
        .foregroundStyle(Theme.textPrimary)
        .font(.system(size: 12))
        .overlay(alignment: .top) {
            if palette { paletteOverlay }
        }
        .background { shortcuts }
        .alert("Styrman", isPresented: Binding(
            get: { errorConnection != nil },
            set: { if !$0 { errorConnection?.lastError = nil } }
        ), presenting: errorConnection) { connection in
            Button("OK") { connection.lastError = nil }
        } message: { connection in
            let message = connection.lastError ?? ""
            Text(machines.several ? "\(connection.host): \(message)" : message)
        }
        .waitingSheet(item: $sheet, onDismiss: { conversationFocusGeneration += 1 }) { item in sheetView(item) }
        .waitingSheet(item: $workloadMachine) { destination in
            WorkloadSheet(connection: destination.connection)
        }
        .waitingSheet(item: $activeTask, onDismiss: { conversationFocusGeneration += 1 }) { active in
            TaskSheet(task: active.task, initialDetail: active.initialDetail)
                .environment(active.connection)
                .macSheet(width: 540, height: 700)
        }
        .modifier(TaskNotificationRouting(openTask: { active in
            sheet = nil
            activeTask = active
        }, openInbox: {
            activeTask = nil
            sheet = .inbox
        }))
        .waitingPresentation(
            sessionId: tabs.selected?.kind == .conversation ? tabs.selected?.session : nil,
            onDismiss: { conversationFocusGeneration += 1 }
        )
        .task {
            if !restored {
                if tabs.tabs.isEmpty { tabs = initialTabs ?? WorkbenchTabs.restore(savedTabs) }
                if tabs.tabs.isEmpty, let first = machines.sessions.first { open(first.id) }
                restored = true
            }
            for c in machines.all { c.refreshUsage(); c.getSessionBranches() }
        }
        .onChange(of: palette) { _, visible in
            if !visible { paletteFocused = false; if !(panel && panelMode == "Terminal") { conversationFocusGeneration += 1 } }
        }
        .onChange(of: tabs) { _, new in savedTabs = new.saved() }
        .onChange(of: tabs.selected?.session, initial: true) { _, id in
            machines.activeSessionId = id
            if let id { owner(id).getChanges(id); owner(id).getCheckpoints(id) }
        }
        .onChange(of: session?.status) { _, status in
            if let s = session, status != .working { owner(s.id).getChanges(s.id) }
        }
        .onChange(of: machines.all.map(\.state)) { _, _ in
            for c in machines.all where c.state == .connected { c.refreshUsage(); c.getSessionBranches() }
            if let s = session { owner(s.id).getChanges(s.id) }
        }
        .onChange(of: machines.sessions) { _, sessions in
            if tabs.tabs.isEmpty, let first = sessions.first, savedTabs.isEmpty { open(first.id) }
        }
        .onChange(of: machines.requestedSession, initial: true) { _, id in
            if let id { open(id); machines.requestedSession = nil }
        }
        .onChange(of: machines.pushedSession) { _, id in
            if let id { open(id); machines.pushedSession = nil }
        }
        .onChange(of: machines.requestedInbox, initial: true) { _, requested in
            if requested { sheet = .inbox; machines.requestedInbox = false }
        }
        .onChange(of: machines.macCommand?.id) { _, _ in
            if let command = machines.macCommand?.command {
                switch command {
                case .open(let n): tabs.select(n - 1)
                case .newSession: sheet = .newSession
                #if targetEnvironment(macCatalyst)
                case .openTerminal: openTerminal()
                case .toggleTerminal: toggleTerminal()
                case .globalTerminal: openTerminal(global: true)
                #endif
                case .showInbox: sheet = .inbox
                case .showJobs: sheet = .jobs
                case .showWorkload(let id): workloadMachine = machines.workloadDestination(id)
                case .showUsage: sheet = .usage
                case .toggleSidebar: sidebar.toggle()
                case .step(let delta):
                    if let current = tabs.selected, let i = tabs.tabs.firstIndex(of: current) { tabs.select(i + delta) }
                default: break // Conversation handles its own session commands.
                }
            }
        }
    }

    private func open(_ id: String, kind: WorkbenchTab.Kind = .conversation, path: String = "") {
        tabs.open(.init(session: id, kind: kind, path: path))
    }

    private func icon(_ symbol: String, label: String, action: @escaping () -> Void) -> some View {
        Button(action: action) {
            Image(systemName: symbol).font(.system(size: 13, weight: .medium)).frame(width: 28, height: 28)
        }
        .buttonStyle(.plain)
        .help(label)
        .accessibilityLabel(label)
    }

    private var header: some View {
        HStack(spacing: 8) {
            icon("sidebar.left", label: "Explorer") { sidebar.toggle() }
            Text("Styrman").font(.system(size: 15, weight: .semibold))
            Text("WORKBENCH").font(.system(size: 9, weight: .semibold)).tracking(1.4).foregroundStyle(Theme.textSecondary)
            Spacer()
            Button { showPalette() } label: {
                HStack(spacing: 8) {
                    Image(systemName: "magnifyingglass")
                    Text("Command palette")
                    Spacer()
                    Text("⌘K").font(.system(size: 11, design: .monospaced))
                }
                .padding(.horizontal, 10).frame(width: 230, height: 28)
                .background(Theme.bubble, in: RoundedRectangle(cornerRadius: 5))
            }
            .buttonStyle(.plain)
            Spacer()
            StartLeadMenu(connection: machines.shortcutConnection, showStartLead: machines.leadIndex.row == nil,
                          newSession: { sheet = .newSession }) {
                Image(systemName: "plus")
                    .font(.system(size: 13, weight: .medium))
                    .frame(width: 28, height: 28)
            }
            .menuStyle(.button)
            .buttonStyle(.plain)
            .menuIndicator(.hidden)
            .help("New session")
            .accessibilityLabel("New session")
            icon("rectangle.bottomthird.inset.filled", label: "Toggle panel") { panel.toggle() }
            icon("gearshape", label: "Settings") { sheet = .settings }
        }
        .padding(.horizontal, 10).frame(height: 44).background(Theme.surface)
    }

    private var explorer: some View {
        VStack(spacing: 0) {
            HStack {
                Text("EXPLORER").tracking(1.2).font(.system(size: 10, weight: .semibold))
                Spacer()
                icon("arrow.clockwise", label: "Refresh") {
                    machines.retryAll()
                    if let id = session?.id { owner(id).getChanges(id) }
                }
                if machines.stoppableCount > 0 {
                    StopAllAgentsButton()
                        .labelStyle(.iconOnly)
                        .foregroundStyle(Theme.error)
                        .help("Stop all agents")
                }
            }.padding(.leading, 12).padding(.trailing, 4).frame(height: 34)
            ScrollView {
                LazyVStack(alignment: .leading, spacing: 1) {
                    ForEach(rows) { row in treeRow(row) }
                }.padding(.horizontal, 5)
            }
            Divider()
            HStack {
                Text("CHANGES").tracking(1.2).font(.system(size: 10, weight: .semibold))
                Text("\(changes.count)").foregroundStyle(Theme.textSecondary)
                Spacer()
                icon("arrow.clockwise", label: "Refresh changes") {
                    if let id = session?.id { owner(id).getChanges(id) }
                }
            }.padding(.leading, 12).padding(.trailing, 4).frame(height: 34)
            ScrollView {
                LazyVStack(alignment: .leading, spacing: 2) {
                    if let s = session {
                        ForEach(changes, id: \.path) { file in
                            Button { open(s.id, kind: .diff, path: file.path) } label: {
                                HStack(spacing: 6) {
                                    Image(systemName: "doc.text").foregroundStyle(Theme.textSecondary)
                                    VStack(alignment: .leading, spacing: 2) {
                                        Text((file.path as NSString).lastPathComponent).lineLimit(1)
                                        Text((file.path as NSString).deletingLastPathComponent)
                                            .font(.system(size: 9, design: .monospaced))
                                            .foregroundStyle(Theme.textSecondary).lineLimit(1)
                                    }
                                    Spacer(minLength: 0)
                                    DiffCounts(diffs: [file])
                                }.font(.system(size: 11, design: .monospaced))
                                    .padding(.horizontal, 10).padding(.vertical, 5).contentShape(Rectangle())
                                    .background(tabs.selected?.path == file.path ? Theme.bubble : .clear)
                            }.buttonStyle(.plain)
                            .contextMenu { Button("Open File") { open(s.id, kind: .file, path: file.path) } }
                        }
                        if changes.isEmpty {
                            Text(owner(s.id).changes[s.id] == nil ? "Changes not loaded" : "No uncommitted changes")
                                .foregroundStyle(Theme.textSecondary).padding(12)
                        }
                        if owner(s.id).changes[s.id]?.truncated == true {
                            Text("Diff truncated by Mac").foregroundStyle(Theme.attention).padding(10)
                        }
                    } else { Text("Select an agent").foregroundStyle(Theme.textSecondary).padding(12) }
                }
            }.frame(minHeight: 100, idealHeight: 180, maxHeight: 210)
        }.background(Theme.surface)
    }

    private func treeRow(_ row: WorkbenchTree.Row) -> some View {
        let active: Bool = {
            if case .agent(let s) = row.kind { return tabs.selected?.session == s.id }
            return false
        }()
        return Button {
            if case .agent(let s) = row.kind { open(s.id) }
            else if collapsed.contains(row.id) { collapsed.remove(row.id) }
            else { collapsed.insert(row.id) }
        } label: {
            HStack(spacing: 6) {
                switch row.kind {
                case .agent(let s):
                    Circle().fill(s.status == .working ? Theme.live : Theme.color(for: s.status)).frame(width: 6, height: 6)
                    Text(s.agent.displayName).font(.system(size: 10, weight: .semibold)).foregroundStyle(Theme.color(for: s.agent))
                    Text(row.title).lineLimit(1)
                    Spacer(minLength: 0)
                    if s.status == .needsApproval {
                        Image(systemName: "exclamationmark.circle.fill").foregroundStyle(Theme.attention)
                    } else if s.status == .waiting {
                        Image(systemName: "bubble.left").foregroundStyle(Theme.textSecondary)
                    }
                default:
                    Image(systemName: collapsed.contains(row.id) ? "chevron.right" : "chevron.down")
                        .font(.system(size: 9, weight: .semibold)).foregroundStyle(Theme.textSecondary)
                    Image(systemName: row.kind == .machine ? "desktopcomputer" : row.kind == .repo ? "folder" : "point.topleft.down.to.point.bottomright.curvepath")
                        .foregroundStyle(Theme.textSecondary)
                    Text(row.title).fontWeight(row.kind == .machine ? .semibold : .regular).lineLimit(1)
                    Spacer(minLength: 0)
                }
            }
            .padding(.leading, CGFloat(row.depth) * 12 + 5).padding(.trailing, 6).frame(height: 26)
            .background(active ? Theme.bubble : .clear, in: RoundedRectangle(cornerRadius: 4))
            .contentShape(Rectangle())
        }.buttonStyle(.plain)
    }

    private func title(_ tab: WorkbenchTab) -> String {
        if tab.kind != .conversation { return (tab.path as NSString).lastPathComponent }
        let s = owner(tab.session).session(tab.session)
        return s?.name ?? s?.title ?? s?.agent.displayName ?? "Conversation"
    }

    private var tabStrip: some View {
        ScrollView(.horizontal, showsIndicators: false) {
            HStack(spacing: 0) {
                ForEach(tabs.tabs) { tab in
                    HStack(spacing: 6) {
                        Button { tabs.open(tab) } label: {
                            HStack(spacing: 6) {
                                Image(systemName: tab.kind == .conversation ? "bubble.left" : tab.kind == .diff ? "arrow.left.arrow.right" : "doc.text")
                                    .foregroundStyle(tab.kind == .conversation ? Theme.color(for: owner(tab.session).session(tab.session)?.agent ?? .unknown) : Theme.textSecondary)
                                Text(title(tab)).lineLimit(1)
                            }.frame(height: 34)
                        }.buttonStyle(.plain)
                        icon("xmark", label: "Close \(title(tab))") { tabs.close(tab) }
                    }
                    .padding(.leading, 10).padding(.trailing, 2)
                    .background(tabs.selected == tab ? Theme.canvas : Theme.surface)
                    .overlay(alignment: .bottom) {
                        if tabs.selected == tab { Rectangle().fill(Theme.accent).frame(height: 2) }
                    }
                    .overlay(alignment: .trailing) { Rectangle().fill(Theme.hairline).frame(width: 1) }
                    .background { WorkbenchMiddleClick { tabs.close(tab) } }
                    .onDrag {
                        dragging = tab
                        return NSItemProvider(object: title(tab) as NSString)
                    }
                    .onDrop(of: [.text], isTargeted: nil) { _ in
                        guard let dragging else { return false }
                        tabs.move(dragging, before: tab)
                        self.dragging = nil
                        return true
                    }
                    .contextMenu {
                        Button("Close Tab") { tabs.close(tab) }
                        if let i = tabs.tabs.firstIndex(of: tab), i > 0 {
                            Button("Move Left") { tabs.move(tab, before: tabs.tabs[i - 1]) }
                        }
                        if let i = tabs.tabs.firstIndex(of: tab), i + 1 < tabs.tabs.count {
                            Button("Move Right") { tabs.move(tabs.tabs[i + 1], before: tab) }
                        }
                    }
                }
            }
        }.frame(height: 35).background(Theme.surface)
    }

    @ViewBuilder private var editor: some View {
        if let tab = tabs.selected, let s = session {
            switch tab.kind {
            case .conversation:
                NavigationStack { FamilyHost(start: s.id, elsewhere: { open($0) }, onShow: { open($0) }, showsHeader: false) }
                    .environment(\.conversationFocusBlocked, palette || sheet != nil || (panel && panelMode == "Terminal"))
                    .environment(\.conversationFocusGeneration, conversationFocusGeneration)
                    .environment(owner(s.id)).id(ObjectIdentifier(owner(s.id)))
            case .file:
                NavigationStack { FileViewer(path: absolute(tab.path, session: s), sessionFolder: s.cwd) }
                    .environment(owner(s.id)).id(tab)
            case .diff:
                if let file = changes.first(where: { $0.path == tab.path }) {
                    WorkbenchDiffView(file: file) { open(s.id, kind: .file, path: file.path) }
                } else {
                    ContentUnavailableView("Diff unavailable", systemImage: "doc.text", description: Text("Refresh changes, or open the file."))
                }
            }
        } else {
            ContentUnavailableView("Select an agent", systemImage: "sidebar.left",
                                   description: Text("Open a conversation or a changed file from Explorer."))
        }
    }

    private func absolute(_ path: String, session: SessionSummary) -> String {
        path.hasPrefix("/") ? path : ((session.cwd ?? "") as NSString).appendingPathComponent(path)
    }

    private var bottomPanel: some View {
        VStack(spacing: 0) {
            HStack(spacing: 16) {
                ForEach(["Terminal", "Checks", "Problems"], id: \.self) { mode in
                    Button {
                        #if targetEnvironment(macCatalyst)
                        if mode == "Terminal" { openTerminal(newWhenFocused: false); return }
                        #endif
                        panelMode = mode
                    } label: {
                        Text(mode.uppercased()).font(.system(size: 10, weight: panelMode == mode ? .semibold : .regular))
                            .foregroundStyle(panelMode == mode ? Theme.textPrimary : Theme.textSecondary)
                            .frame(height: 30)
                            .overlay(alignment: .bottom) {
                                if panelMode == mode { Rectangle().fill(Theme.accent).frame(height: 2) }
                            }
                    }.buttonStyle(.plain)
                }
                Spacer()
                icon("xmark", label: "Hide panel") { panel = false }
            }.padding(.horizontal, 12)
            Divider()
            #if targetEnvironment(macCatalyst)
            if panelMode == "Terminal" {
                ShortcutTerminalTabs(model: terminalTabs, hide: hideTerminal)
            } else { sessionPanel }
            #else
            sessionPanel
            #endif
        }.background(Theme.surface)
    }

    @ViewBuilder private var sessionPanel: some View {
            if let s = session {
                WorkbenchPanelContent(session: s, mode: panelMode, sampleOutput: sampleOutput) { path in
                    open(s.id, kind: .file, path: path)
                }.environment(owner(s.id)).id(s.id)
            } else { Spacer(); Text("No session selected").foregroundStyle(Theme.textSecondary); Spacer() }
    }

    #if targetEnvironment(macCatalyst)
    private func openTerminal(global: Bool = false, newWhenFocused: Bool = true) {
        let connection = global ? machines.lastTerminalConnection : machines.shortcutConnection
        let folder = global ? TerminalShortcut.folder(session: nil, last: connection.lastTerminalFolder, home: connection.folders?.home) : machines.shortcutFolder
        terminalTabs.open(on: connection, folder: folder, forceNew: !global && newWhenFocused && panel && panelMode == "Terminal" && terminalTabs.focused)
        panelMode = "Terminal"
        panel = true
    }

    private func hideTerminal() {
        panel = false
        conversationFocusGeneration += 1
    }

    private func toggleTerminal() {
        if panel && panelMode == "Terminal" { hideTerminal() }
        else { openTerminal(newWhenFocused: false) }
    }
    #endif

    private var statusBar: some View {
        HStack(spacing: 12) {
            if let s = session {
                Label(s.repoName, systemImage: "folder").lineLimit(1)
                Label(s.ownBranch ?? owner(s.id).changes[s.id]?.branch ?? "Unknown branch",
                      systemImage: "point.topleft.down.to.point.bottomright.curvepath").lineLimit(1)
                if let checks = s.checks {
                    Label(checks.isRunning ? "Checking" : checks.isPassed ? "Checks passed" : "Checks failed",
                          systemImage: checks.isPassed ? "checkmark.circle" : checks.isRunning ? "clock" : "xmark.circle")
                        .foregroundStyle(checks.isBad ? Theme.error : checks.isPassed ? Theme.live : Theme.textSecondary)
                } else {
                    Label("No checks", systemImage: "minus.circle").foregroundStyle(Theme.textSecondary)
                }
            }
            Button { sheet = .inbox } label: {
                Label("\(waiting.count) waiting", systemImage: "bell").foregroundStyle(waiting.isEmpty ? Theme.textSecondary : Theme.attention)
            }.buttonStyle(.plain)
            Spacer(minLength: 0)
            Button { sheet = .usage } label: {
                HStack(spacing: 10) {
                    ForEach((session.map { owner($0.id) } ?? machines.current).usage ?? []) { provider in
                        HStack(spacing: 4) {
                            Text(provider.name).fontWeight(.medium)
                            ForEach(Array(provider.windows.prefix(2).enumerated()), id: \.offset) { _, window in
                                Text("\(window.title == "5-hour" ? "5h" : window.title == "Weekly" ? "7d" : window.title) \(Int((window.usedFraction * 100).rounded()))%")
                                    .font(.system(size: 10, design: .monospaced))
                            }
                        }.lineLimit(1)
                    }
                }
            }.buttonStyle(.plain)
        }.font(.system(size: 10)).padding(.horizontal, 10).frame(height: 27).background(Theme.surface)
    }

    private struct Action: Identifiable {
        let title: String
        let symbol: String
        let run: () -> Void
        var id: String { title }
    }
    private var actions: [Action] {
        var result: [Action] = [
            .init(title: "New Session (⌘N)", symbol: "plus") { sheet = .newSession },
            .init(title: "Run Form", symbol: "list.bullet.rectangle") { sheet = .forms },
            .init(title: "Open Inbox", symbol: "bell") { sheet = .inbox },
            .init(title: "Review oldest waiting", symbol: "checkmark.circle") {
                guard let item = waiting.first else { sheet = .inbox; return }
                machines.request(item.session.id, on: item.connection)
            },
            .init(title: "Toggle Bottom Panel", symbol: "rectangle.bottomthird.inset.filled") { panel.toggle() },
            .init(title: "Settings", symbol: "gearshape") { sheet = .settings }
        ]
        #if targetEnvironment(macCatalyst)
        result.append(.init(title: "Open Terminal (⌘T)", symbol: "terminal") { openTerminal() })
        result.append(.init(title: "Toggle Terminal (⌃`)", symbol: "terminal") { toggleTerminal() })
        #endif
        for s in machines.sessions {
            result.append(.init(title: "Switch Agent: \(s.name ?? s.title ?? s.id) · \(s.agent.displayName)", symbol: "bubble.left") { open(s.id) })
        }
        if let s = session {
            let conn = owner(s.id)
            let crew = CrewGraph.build(for: s.id, in: conn.sessions, timelineFor: { _ in nil })
            for direction in [-1, 1] {
                if let target = AgentNavigation.target(from: s.id, direction: direction, sessions: conn.sessions,
                                                       position: { crew?.position(of: $0) }) {
                    result.append(.init(title: direction < 0 ? "Previous Agent" : "Next Agent",
                                        symbol: direction < 0 ? "arrow.left" : "arrow.right") { open(target) })
                }
            }
            for f in changes {
                result.append(.init(title: "Open Diff: \(f.path)", symbol: "arrow.left.arrow.right") { open(s.id, kind: .diff, path: f.path) })
                result.append(.init(title: "Open File: \(f.path)", symbol: "doc.text") { open(s.id, kind: .file, path: f.path) })
            }
            if query.hasPrefix("file "), query.count > 5 {
                let path = String(query.dropFirst(5))
                result.insert(.init(title: query, symbol: "doc.text") { open(s.id, kind: .file, path: path) }, at: 0)
            }
        }
        return result.compactMap { action in WorkbenchMatch.score(query, in: action.title).map { (action, $0) } }
            .sorted { $0.1 > $1.1 }.prefix(40).map(\.0)
    }

    private func showPalette() { query = ""; palette = true; paletteFocused = true }
    private func execute(_ action: Action) { palette = false; action.run() }
    private var paletteOverlay: some View {
        ZStack(alignment: .top) {
            Color.black.opacity(0.18).ignoresSafeArea().onTapGesture { palette = false }
            VStack(spacing: 0) {
                HStack {
                    Image(systemName: "magnifyingglass")
                    TextField("Type a command or file <path>", text: $query)
                        .focused($paletteFocused)
                        .onSubmit { if let first = actions.first { execute(first) } }
                    icon("xmark", label: "Close palette") { palette = false }
                        .keyboardShortcut(.cancelAction)
                }.padding(12)
                Divider()
                ScrollView {
                    LazyVStack(spacing: 0) {
                        ForEach(Array(actions.enumerated()), id: \.offset) { i, action in
                            Button { execute(action) } label: {
                                Label(action.title, systemImage: action.symbol)
                                    .lineLimit(1).frame(maxWidth: .infinity, alignment: .leading)
                                    .padding(10).background(i == 0 ? Theme.bubble : .clear)
                            }.buttonStyle(.plain)
                        }
                    }
                }.frame(maxHeight: 320)
            }.background(Theme.surface).clipShape(RoundedRectangle(cornerRadius: 8))
                .overlay(RoundedRectangle(cornerRadius: 8).strokeBorder(Theme.hairline))
                .shadow(radius: 15, y: 6).frame(maxWidth: 490).padding(.top, 48).padding(.horizontal, 20)
                .onAppear { paletteFocused = true }
        }
    }

    private var shortcuts: some View {
        VStack {
            Button("Palette") { showPalette() }.keyboardShortcut("k")
            Button("Commands") { showPalette() }.keyboardShortcut("p", modifiers: [.command, .shift])
            Button("Panel") { panel.toggle() }.keyboardShortcut("j")
            Button("Close Tab") { if let tab = tabs.selected { tabs.close(tab) } }.keyboardShortcut("w")
            #if !targetEnvironment(macCatalyst)
            ForEach(1...9, id: \.self) { n in
                Button("Tab \(n)") { tabs.select(n - 1) }.keyboardShortcut(KeyEquivalent(Character("\(n)")))
            }
            #endif
        }.opacity(0).frame(width: 0, height: 0).accessibilityHidden(true)
    }

    @ViewBuilder private func sheetView(_ item: Sheet) -> some View {
        switch item {
        case .newSession: NewSessionView(prefillCurrentFolder: true).macSheet()
        case .settings: SettingsView().macSheet()
        case .usage: UsageView().macSheet()
        case .forms: FormsView { id, conn in sheet = nil; machines.request(id, on: conn) }
        case .jobs: JobsView { id, conn in sheet = nil; machines.request(id, on: conn) }
        case .inbox:
            NavigationStack {
                InboxView(open: { id in sheet = nil; open(id) }, openJobSession: { id, conn in
                    sheet = nil; machines.request(id, on: conn)
                })
                .toolbar { ToolbarItem(placement: .cancellationAction) { Button("Close") { sheet = nil } } }
            }.macSheet()
        }
    }
}
