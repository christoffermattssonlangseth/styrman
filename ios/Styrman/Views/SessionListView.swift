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

struct SessionListView: View {
    @Environment(Machines.self) private var machines
    @State private var showSettings = false
    @State private var showAbout = false
    @State private var showNewSession = false
    @State private var showUsage = false
    @State private var showInbox = false
    @State private var showPipeline = false
    #if targetEnvironment(macCatalyst)
    @State private var sidebarNavigation = SidebarNavigation()
    private var path: [String] {
        get { sidebarNavigation.path }
        nonmutating set { sidebarNavigation.path = newValue }
    }
    #else
    @State private var path: [String] = []
    #endif
    /// Sections folded shut (Done starts so).
    @State private var folded: Set<String> = ["Done"]
    /// Sessions whose older helpers are unfolded.
    @State private var openHelpers: Set<String> = []
    /// Sessions whose helpers you've shown (helpers start folded away, behind the
    /// count next to their session).
    @State private var shownHelpers: Set<String> = []
    /// Sessions whose helpers are all hidden: every one you haven't shown.
    private var shutHelpers: Set<String> { Set(all.map(\.id)).subtracting(shownHelpers) }
    @State private var ending: SessionSummary?
    @State private var renaming: SessionSummary?
    @State private var order = SessionOrder.shared
    #if targetEnvironment(macCatalyst)
    @Environment(\.openWindow) private var openWindow
    #endif

    // Every machine's sessions together (worked out once per change, in Machines):
    // what needs you comes first wherever it runs.
    private var all: [SessionSummary] { machines.sessions }
    private var needsYou: [SessionSummary] { machines.grouped.needsYou }
    private var working: [SessionSummary] { machines.grouped.working }
    /// Everything not done, in one list: where something happened last on top
    /// (each row shows whether it works or waits for you).
    private var active: [SessionSummary] {
        let ids = Set((needsYou + working).map(\.id))
        return all.filter { ids.contains($0.id) }
    }
    private var done: [SessionSummary] { machines.grouped.done }
    /// The machine a session is on.
    private func owner(_ id: String) -> DaemonConnection { machines.connection(for: id) }
    /// A machine with something to say (an error from what you asked of it).
    private var erring: DaemonConnection? { machines.all.first { $0.lastError != nil } }

    /// Command instead of the chats: every agent in one feed, one message box.
    @AppStorage("commandMode") private var commandMode = false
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
        } else if commandMode {
            CommandView(open: { id in
                commandMode = false
                show(id)
            }, close: { commandMode = false })
        } else {
            chats
        }
        #else
        if commandMode {
            CommandView(open: { id in
                commandMode = false
                show(id)
            }, close: { commandMode = false })
        } else {
            chats
        }
        #endif
    }

    @ViewBuilder private var chats: some View {
        #if targetEnvironment(macCatalyst)
        // The Mac: sessions on the left, the open one on the right. `path` is the
        // same as on the phone: its first id is the open session, the rest are
        // opened on top of it (a helper's chat).
        NavigationSplitView {
            sessions
                .navigationSplitViewColumnWidth(min: 260, ideal: SidebarWidth.saved, max: 480)
                .background(SidebarWidth())
                // The list's buttons in a bar of their own: in the Mac's toolbar
                // they crash its layout once a session is open beside them.
                .safeAreaInset(edge: .bottom) { macBar }
        } detail: {
            CatalystSessionDetail(navigation: sidebarNavigation)
        }
        #else
        NavigationStack(path: $path) {
            sessions
                // Each session talks to its own machine.
                .navigationDestination(for: String.self) { id in
                    SessionDetailView(sessionId: id).environment(owner(id))
                }
        }
        #endif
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
                #endif
                .sheet(isPresented: $showUsage) { UsageView() }
                .sheet(isPresented: $showInbox) {
                    NavigationStack {
                        InboxView(open: { id in showInbox = false; show(id) })
                            .toolbar {
                                ToolbarItem(placement: .cancellationAction) { Button("Close") { showInbox = false } }
                            }
                    }
                }
                .sheet(isPresented: $showPipeline) { PipelineView() }
                .sheet(isPresented: $showSettings) { SettingsView() }
                .sheet(isPresented: $showAbout) { AboutView() }
                .sheet(isPresented: $showNewSession) { NewSessionView() }
                .refreshable { machines.retryAll() }
                .onChange(of: machines.requestedSession, initial: true) { _, id in open(id) }
                .onChange(of: machines.pushedSession) { _, id in
                    guard let id else { return }
                    if path.last != id { path.append(id) }
                    machines.pushedSession = nil
                }
                .task { await AppDelegate.enablePush() }
                // Fetch the active sessions' conversations ahead, so opening one is instant.
                .onChange(of: activeIds, initial: true) { _, ids in machines.preload(ids) }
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
                    default: break
                    }
                }
                #endif
    }

    // Kept apart from `body`: in one expression it's too much for the type checker.
    private var list: some View {
        List {
            SummaryHeader()
                .plainRow(top: 2, bottom: 4)
            ForEach(machines.all, id: \.credentials?.deviceId) { c in
                if c.state == .unauthorized {
                    UnpairedCard().environment(c).plainRow()
                } else if machines.several, c.troubled {
                    // One machine down: say so here; the others carry on.
                    OfflineRow().environment(c).plainRow()
                }
                ForEach(c.warnings, id: \.self) { w in
                    Label(machines.several ? "\(c.host): \(w)" : w, systemImage: "exclamationmark.triangle")
                        .font(.footnote).foregroundStyle(.orange).plainRow()
                }
            }
            if order.mode == .fixed {
                // One list in your order: nothing moves unless you move it.
                let tops = order.ordered(all)
                let topIds = Set(tops.map(\.id))
                cards(tops + all.filter { !topIds.contains($0.id) }, arranging: true)
            } else {
                cards(active)
                group(SessionSection.done.title, done)
            }
        }
        .onAppear {
            folded = SessionSection.migrateFolded(folded)
        }
        .listStyle(.plain)
        .scrollContentBackground(.hidden)
        .background(HomeBackground())
        // Only sessions moving (joining, leaving, changing section) animate.
        .animation(.snappy, value: machines.layout)
        .overlay {
            if all.isEmpty && machines.all.contains(where: { $0.state == .connected && $0.sessionsLoaded }) {
                ContentUnavailableView {
                    Label { Text("No shared sessions") } icon: { WheelMark(size: 56) }
                } description: {
                    Text("Type **/styr** in Claude Code, Codex or agy on \(machines.several ? "your machines" : machines.current.host), or start one with **+**.")
                }
                .padding(.top, 120)
            }
        }
        // Only a connection that stays down gets a word; quick reconnects (coming
        // back to the app) don't.
        .overlay(alignment: .bottom) {
            if !machines.several, machines.current.troubled, machines.current.state != .unauthorized {
                ConnectionPill().environment(machines.current).padding(.bottom, 12)
                    .transition(.move(edge: .bottom).combined(with: .opacity))
            }
        }
        .animation(.snappy, value: machines.all.map(\.troubled))
    }

    /// Agents waiting for you, as the Inbox lists them, plus any digest rows.
    private var inboxCount: Int {
        InboxFilter.visible(machines.all.filter { $0.state == .connected }.flatMap(\.sessions),
                            cleared: InboxCleared.load()).count
            + machines.digestItems.count
    }

    private var inboxIcon: some View {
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
        }
        // On the left, on its own: on an iPhone the right side is full, and a sixth
        // button there drops into an overflow menu where nobody finds it.
        ToolbarItem(placement: .topBarLeading) {
            Button { showNewSession = true } label: { Image(systemName: "plus") }
                .accessibilityLabel("New session")
                .disabled(!machines.all.contains { $0.state == .connected })
        }
        ToolbarItem(placement: .topBarTrailing) {
            Button { showInbox = true } label: { inboxIcon }
                .accessibilityLabel(inboxCount == 0 ? "Inbox" : "Inbox, \(inboxCount) waiting")
        }
        ToolbarItem(placement: .topBarTrailing) {
            Button { commandMode = true } label: { Image(systemName: "sparkles") }
                .accessibilityLabel("Command")
        }
        // Few enough buttons that iOS never folds them into its own overflow ⋯, which
        // is rebuilt whenever any agent updates and then doesn't open. This menu's
        // content never changes, so it stays put while you tap.
        ToolbarItem(placement: .topBarTrailing) {
            Menu {
                Button { showPipeline = true } label: { Label("Pipeline", systemImage: "checklist") }
                Button { showUsage = true } label: { Label("Usage", systemImage: "chart.bar") }
                Divider()
                Button { showSettings = true } label: { Label("Settings", systemImage: "gearshape") }
            } label: { Image(systemName: "ellipsis.circle") }
                .accessibilityLabel("More")
        }
    }

    #if targetEnvironment(macCatalyst)
    /// The sessions in the order the list shows them (folded sections and helpers left out).
    private var shownOrder: [String] {
        if order.mode == .fixed {
            let tops = order.ordered(all)
            let topIds = Set(tops.map(\.id))
            return SessionLine.lines(tops + all.filter { !topIds.contains($0.id) }, open: openHelpers, shut: shutHelpers)
                .compactMap { if case .session(let s, _) = $0 { s.id } else { nil } }
        }
        return [
            ("", active),
            (SessionSection.done.title, done),
        ]
            .filter { !folded.contains($0.0) }
            .flatMap { title, items in
                SessionLine.lines(items, open: openHelpers, shut: shutHelpers).compactMap { line in
                    if case .session(let s, _) = line { s.id } else { nil }
                }
            }
    }

    /// The Mac's buttons under the list (with ⌘N and ⌘,).
    private var macBar: some View {
        VStack(spacing: 0) {
            Divider().overlay(Theme.hairline)
            HStack(spacing: 10) {
                Button { showNewSession = true } label: {
                    Label("New session", systemImage: "plus")
                        .font(.footnote.weight(.medium))
                }
                .disabled(!machines.all.contains { $0.state == .connected })
                Spacer(minLength: 4)
                Button { showInbox = true } label: { inboxIcon }
                    .help("Inbox: everything waiting for you")
                Button { commandMode = true } label: { Label("Command", systemImage: "sparkles") }
                    .labelStyle(.iconOnly)
                    .help("Command: all agents in one feed")
                Button { showPipeline = true } label: { Label("Pipeline", systemImage: "checklist") }
                    .labelStyle(.iconOnly)
                Button { showUsage = true } label: { Label("Usage", systemImage: "chart.bar") }
                    .labelStyle(.iconOnly)
                Button { openWindow(id: "settings") } label: { Label("Settings", systemImage: "gearshape") }
                    .labelStyle(.iconOnly)
                Button { showAbout = true } label: { Label("About Styrman", systemImage: "info.circle") }
                    .labelStyle(.iconOnly)
            }
            .font(.subheadline.weight(.medium))
            .foregroundStyle(Theme.textPrimary)
            .buttonStyle(.plain)
            .padding(.horizontal, 12)
            .frame(height: 38)
            .background(Theme.canvas)
        }
        // The menu bar's New Session (⌘N), Session 1…9 (⌘1…⌘9, the sessions as the
        // list shows them, top to bottom) and Previous/Next Session (⌘↑/⌘↓).
        .onChange(of: machines.macCommand?.id) { _, _ in
            switch machines.macCommand?.command {
            case .newSession: showNewSession = true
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
    #endif

    private var endingShown: Binding<Bool> {
        Binding(get: { ending != nil }, set: { if !$0 { ending = nil } })
    }

    private var errorShown: Binding<Bool> {
        Binding(get: { erring != nil && path.isEmpty },
                set: { if !$0 { erring?.lastError = nil } })
    }

    /// Kept live in the background, approvals first so their cards can show them.
    private var activeIds: [String] {
        let all = working + needsYou
        let asking = all.filter { $0.status == .needsApproval }
        return (asking + all.filter { $0.status != .needsApproval }).prefix(8).map(\.id)
    }

    /// From a notification, the Live Activity or the widget: on top of everything.
    private func open(_ id: String?) {
        guard let id else { return }
        showSettings = false
        showUsage = false
        showInbox = false
        showNewSession = false
        path = [id]
        machines.requestedSession = nil
    }

    @ViewBuilder
    private func group(_ title: String, _ items: [SessionSummary]) -> some View {
        if !items.isEmpty {
            let shut = folded.contains(title)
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
            .plainRow(top: 16, bottom: 6)
            if !shut { cards(items) }
        }
    }

    /// Each session, with its helpers, as a card of its own.
    /// `arranging`: your own order, where a session's top line can be dragged
    /// up or down (its helpers go with it).
    @ViewBuilder
    private func cards(_ items: [SessionSummary], arranging: Bool = false) -> some View {
        let activity = SessionSummary.familyActivity(items)
        let lines = SessionLine.lines(items, open: openHelpers, shut: shutHelpers)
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
                    row(s, under: parent, helpers: SessionLine.helperAgents(of: s.id, in: items),
                        first: first, last: last, gap: gap,
                        familyUpdatedMs: parent == nil ? activity.latest[activity.roots[s.id] ?? s.id] : nil)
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
    private func moreRow(_ parent: String, _ hidden: Int, last: Bool) -> some View {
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
    private func lessRow(_ parent: String, last: Bool) -> some View {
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

    /// A helper of `s` waiting for your approval.
    private func helperAsking(_ s: SessionSummary, in connection: DaemonConnection) -> SessionSummary? {
        connection.sessions
            .filter { $0.helperOf == s.id && $0.status == .needsApproval }
            .max { $0.updatedMs < $1.updatedMs }
    }

    /// The approval to show on `s`'s card: its own, else a helper's.
    private func approval(for s: SessionSummary, in connection: DaemonConnection) -> (SessionSummary, PermissionItem)? {
        for who in [s.status == .needsApproval ? s : nil, helperAsking(s, in: connection)].compactMap({ $0 }) {
            let tl = connection.timeline(for: who.id)
            if tl.isLive, let p = tl.openPermissions.last { return (who, p) }
        }
        return nil
    }

    /// One line a session, the section's rows sharing one rounded block.
    private func row(_ s: SessionSummary, under parent: SessionSummary?, helpers: [AgentKind],
                     first: Bool, last: Bool, gap: CGFloat, familyUpdatedMs: Int64?) -> some View {
        card(s, under: parent, helpers: helpers, first: first, last: last, gap: gap,
             familyUpdatedMs: familyUpdatedMs)
    }

    private func card(_ s: SessionSummary, under parent: SessionSummary?, helpers: [AgentKind],
                      first: Bool, last: Bool, gap: CGFloat, familyUpdatedMs: Int64?) -> some View {
        let connection = owner(s.id)
        let timeline = connection.timeline(for: s.id)
        let asker = s.helperOf.flatMap { connection.session($0) }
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
            // A helper's question goes on its lead's card, right in front of you
            // (its own row, often folded away, only says Approve).
            if parent == nil, let (who, permission) = approval(for: s, in: connection) {
                Divider()
                    .overlay(Theme.hairline)
                    .padding(.horizontal, Theme.Spacing.lg)
                VStack(alignment: .leading, spacing: Theme.Spacing.sm) {
                    if who.id != s.id { HelperAsks(helper: who) }
                    SessionQuickApproval(session: who.id, cwd: who.cwd, permission: permission)
                        .environment(connection)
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
            accentBar: s.status == .needsApproval || (parent == nil && helperAsking(s, in: connection) != nil)
                ? Theme.attention : (s.status == .error ? Theme.error : nil)
        )
        .swipeActions(edge: .trailing) {
            Button(s.status == .done ? "Remove" : "Stop sharing", role: .destructive) {
                connection.stopSharing(s.id)
            }
            if s.canEnd {
                Button("End") { ending = s }.tint(.orange)
            }
        }
        .swipeActions(edge: .leading) {
            Button("Rename") { renaming = s }.tint(.blue)
        }
        .contextMenu {
            if order.mode == .fixed, parent == nil {
                Button { withAnimation(.snappy) { order.moveToTop(s.id) } } label: {
                    Label("Move to top", systemImage: "arrow.up.to.line")
                }
                Button { withAnimation(.snappy) { order.moveToBottom(s.id) } } label: {
                    Label("Move to bottom", systemImage: "arrow.down.to.line")
                }
                Divider()
            }
            Button { renaming = s } label: { Label("Rename…", systemImage: "pencil") }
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
                SessionDetailView(sessionId: id).environment(machines.connection(for: id))
                    .navigationDestination(for: String.self) { id in
                        SessionDetailView(sessionId: id).environment(machines.connection(for: id))
                    }
            } else {
                ContentUnavailableView {
                    Label { Text("No session open") } icon: { WheelMark(size: 48) }
                } description: {
                    Text("Choose one on the left.")
                }
            }
        }
    }
}

private struct SidebarSelectionHighlight: View {
    let navigation: SidebarNavigation
    let session: String

    var body: some View {
        if navigation.selected == session {
            let shape = RoundedRectangle(cornerRadius: Theme.Radius.card, style: .continuous)
            shape.fill(Theme.bubble)
                .overlay(alignment: .leading) {
                    Rectangle().fill(Theme.textPrimary).frame(width: 2)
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

    var body: some View {
        if let allow = permission.options.first(where: { $0.kind == .allowOnce }) {
            VStack(alignment: .leading, spacing: Theme.Spacing.sm) {
                if let diffs = connection.timeline(for: session).diffs(for: permission) {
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
                // In a narrow column (the Mac's sidebar) or large Dynamic Type, fall back to
                // icon-only buttons so labels never squeeze into vertical slivers.
                ViewThatFits(in: .horizontal) {
                    approvalButtons(allow: allow, deny: deny, rest: rest, compact: false)
                    approvalButtons(allow: allow, deny: deny, rest: rest, compact: true)
                }
                .disabled(answering || connection.state != .connected)
            }
            .frame(maxWidth: .infinity, alignment: .leading)
        }
    }

    private func approvalButtons(allow: PermissionOption, deny: PermissionOption?, rest: [PermissionOption],
                                 compact: Bool) -> some View {
        HStack(spacing: Theme.Spacing.sm) {
            Button { answer(allow) } label: {
                Label("Allow once", systemImage: "checkmark")
                    .labelStyle(compact ? AnyLabelStyle.iconOnly : .titleAndIcon)
                    .fixedSize()
            }
            .buttonStyle(StyrmanPrimaryButtonStyle())
            .accessibilityLabel("Allow once")
            if let deny {
                Button(role: .destructive) { answer(deny) } label: {
                    Label("Deny", systemImage: "xmark")
                        .labelStyle(compact ? AnyLabelStyle.iconOnly : .titleAndIcon)
                        .fixedSize()
                }
                .buttonStyle(StyrmanDestructiveButtonStyle())
                .accessibilityLabel("Deny")
            }
            if !rest.isEmpty {
                Menu {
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
        let color: Color = connection.state == .connected ? .green : connection.troubled ? .gray : .orange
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
            Text(title).font(.footnote.weight(.semibold)).foregroundStyle(Theme.textSecondary)
            Text("\(count)").font(.footnote).monospacedDigit().foregroundStyle(.tertiary)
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
                    .fill(Theme.surface)
                    .overlay(shape.strokeBorder(Theme.hairline, lineWidth: 1))
                    .overlay(alignment: .leading) {
                        if let accentBar {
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

    /// Agent kinds of a session's helpers, newest first, for the overlapping avatar toggle.
    static func helperAgents(of id: String, in items: [SessionSummary]) -> [AgentKind] {
        items
            .filter { $0.helperOf == id && $0.id != id }
            .sorted(by: SessionSummary.newerFirst)
            .map(\.agent)
    }

    /// `open`: sessions whose older helpers are unfolded; `shut`: sessions whose
    /// helpers are all hidden.
    static func lines(_ items: [SessionSummary], open: Set<String>, shut: Set<String> = []) -> [SessionLine] {
        let ids = Set(items.map(\.id))
        var drawn = Set<String>()
        var out: [SessionLine] = []
        func add(_ t: SessionSummary) {
            drawn.insert(t.id)
            let helpers = items.filter { $0.helperOf == t.id && !drawn.contains($0.id) }
                .sorted(by: SessionSummary.newerFirst)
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
        for t in items where t.helperOf.map({ !ids.contains($0) }) ?? true { add(t) }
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
enum SessionSection: Comparable {
    /// Family precedence: a waiting lead with a working helper stays in `.working`
    /// (except `.needsApproval`/`.error`, which always lift the family to `.needsYou`).
    case working, needsYou, done

    /// Display order in the session list: what needs you rises to the top.
    static let displayOrder: [SessionSection] = [.needsYou, .working, .done]

    var title: String {
        switch self {
        case .needsYou: "Needs you"
        case .working: "Working"
        case .done: "Done"
        }
    }

    static let legacyNeedsTitle = "Needs attention"

    /// Migrate persisted/in-memory folded section titles from the old "Needs attention"
    /// label to "Needs you" so a folded section stays folded.
    static func migrateFolded(_ keys: Set<String>) -> Set<String> {
        guard keys.contains(legacyNeedsTitle) else { return keys }
        var out = keys
        out.remove(legacyNeedsTitle)
        out.insert(SessionSection.needsYou.title)
        return out
    }

    static func of(_ s: SessionSummary, in all: [SessionSummary]) -> SessionSection {
        let top = root(of: s, in: all)
        let family = all.filter { $0.id == top.id || root(of: $0, in: all).id == top.id } + [s]
        if family.contains(where: { $0.status == .needsApproval || $0.status == .error }) { return .needsYou }
        return family.map(own).min() ?? own(s)
    }

    /// The session's own section, ignoring its family.
    static func own(_ s: SessionSummary) -> SessionSection {
        if s.isResting { return .done }
        switch s.status {
        case .needsApproval, .waiting, .error: return .needsYou
        case .working: return .working
        case .done, .unknown: return .done
        }
    }

    /// Every session's section at once: each family's worked out once.
    static func sections(_ all: [SessionSummary]) -> [String: SessionSection] {
        var rootOf: [String: String] = [:]
        var families: [String: [SessionSummary]] = [:]
        for s in all {
            let r = root(of: s, in: all).id
            rootOf[s.id] = r
            families[r, default: []].append(s)
        }
        var byRoot: [String: SessionSection] = [:]
        var out: [String: SessionSection] = [:]
        for s in all {
            let r = rootOf[s.id] ?? s.id
            if let known = byRoot[r] {
                out[s.id] = known
                continue
            }
            let family = families[r] ?? [s]
            let section = family.contains { $0.status == .needsApproval || $0.status == .error } ? .needsYou : family.map(own).min() ?? own(s)
            byRoot[r] = section
            out[s.id] = section
        }
        return out
    }

    /// The session at the top of `s`'s helpers chain (that's in the list). Two that
    /// asked each other have no top: each counts as its own.
    static func root(of s: SessionSummary, in all: [SessionSummary]) -> SessionSummary {
        var current = s
        var seen: Set<String> = [s.id]
        while let up = current.helperOf, let parent = all.first(where: { $0.id == up }) {
            if seen.contains(parent.id) { return s }
            seen.insert(parent.id)
            current = parent
        }
        return current
    }
}

extension SessionSummary {
    /// The list's order: newest session first. Fixed, so a session doesn't jump
    /// about each time it does something (only moving between sections).
    static func newerFirst(_ a: SessionSummary, _ b: SessionSummary) -> Bool {
        a.createdMs != b.createdMs ? a.createdMs > b.createdMs : a.id > b.id
    }

    /// When the agent last answered or asked something (an older Mac's daemon
    /// doesn't say: its last activity).
    var spokeOrUpdatedMs: Int64 { spokeMs ?? updatedMs }

    /// The time shown on a lead card and used to order the family: when the lead
    /// last answered or asked you something, or a helper asked you something (a
    /// helper's answers go to the agent that asked it, not to you).
    static func familyActivity(_ all: [SessionSummary]) -> (roots: [String: String], latest: [String: Int64]) {
        var rootOf: [String: String] = [:]
        var latest: [String: Int64] = [:]
        for s in all {
            let r = SessionSection.root(of: s, in: all).id
            rootOf[s.id] = r
            guard s.id == r || s.status == .needsApproval || s.status == .error else { continue }
            latest[r] = max(latest[r] ?? .min, s.spokeOrUpdatedMs)
        }
        return (rootOf, latest)
    }

    /// Where the agent answered or asked something last comes first (not every
    /// step while it works). A session and its helpers move together, so they
    /// stay one card.
    static func byActivity(_ all: [SessionSummary]) -> [SessionSummary] {
        let (rootOf, latest) = familyActivity(all)
        return all.sorted { a, b in
            let ra = rootOf[a.id] ?? a.id, rb = rootOf[b.id] ?? b.id
            let la = latest[ra] ?? a.spokeOrUpdatedMs, lb = latest[rb] ?? b.spokeOrUpdatedMs
            if la != lb { return la > lb }
            if ra != rb { return ra > rb }
            if (a.id == ra) != (b.id == rb) { return a.id == ra }
            return newerFirst(a, b)
        }
    }

    /// A helper that answered and waits for its agent, not for you.
    var isResting: Bool { helperOf != nil && status == .waiting }
}

/// A row greys a little under your finger.
private struct RowPressStyle: ButtonStyle {
    func makeBody(configuration: Configuration) -> some View {
        configuration.label
            .background(Color.primary.opacity(configuration.isPressed ? 0.06 : 0))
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
        let tint = Theme.color(for: agent)
        switch status {
        case .working:
            HStack(spacing: 5) {
                WorkingHelm(color: tint)
                    .frame(width: 15, height: 15)
                Text(Seaway.label(activity))
                    .lineLimit(1)
            }
            .font(.caption.weight(.medium))
            .foregroundStyle(Theme.textPrimary)
            .padding(.horizontal, 8)
            .padding(.vertical, 4)
            .background(Theme.bubble, in: Capsule())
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
        let shown = Array(agents.prefix(3))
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

    private var leadBody: some View {
        #if targetEnvironment(macCatalyst)
        let avatarSize: CGFloat = 32
        let avatarRadius: CGFloat = 9
        let padH: CGFloat = 12
        let padV: CGFloat = 8
        #else
        let avatarSize: CGFloat = 36
        let avatarRadius: CGFloat = 10
        let padH: CGFloat = 14
        let padV: CGFloat = 10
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
                            Text(heading)
                                .font(.headline.weight(.semibold))
                                .foregroundStyle(isDone ? Theme.textSecondary : Theme.textPrimary)
                                .lineLimit(1)
                            if let machine {
                                Text(machine)
                                    .font(.caption2.weight(.medium))
                                    .foregroundStyle(Theme.textSecondary)
                                    .lineLimit(1)
                                    .padding(.horizontal, 6).padding(.vertical, 2)
                                    .background(Theme.bubble, in: Capsule())
                                    .layoutPriority(-1)
                                    .accessibilityLabel("on \(machine)")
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
        .frame(maxWidth: .infinity, minHeight: 44, alignment: .leading)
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
                .font(.caption).monospacedDigit().foregroundStyle(Theme.textSecondary)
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

func shortPath(_ p: String) -> String {
    if let r = p.range(of: #"^/Users/[^/]+"#, options: .regularExpression) {
        return "~" + p[r.upperBound...]
    }
    return p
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
    @State private var choices: [AgentKind: String] = [:]
    @State private var voices = VoiceChoice.available()
    @State private var macOn = MacVoice.on
    @State private var macChoices: [AgentKind: String] = [:]
    @Environment(\.scenePhase) private var scenePhase

    private var macReady: Bool { speaker.macStatus?.ready == true }
    private var usesMac: Bool { macReady && macOn }

    var body: some View {
        Section {
            Toggle("Read replies aloud", isOn: $speaker.autoRead)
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
        .onAppear {
            reload()
            Task { await speaker.refreshMac() }
        }
        // Back from iOS Settings after downloading a voice.
        .onChange(of: scenePhase) { _, phase in if phase == .active { reload() } }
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
        return w >= 260 && w <= 480 ? w : 300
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
            split.minimumPrimaryColumnWidth = 260
            split.maximumPrimaryColumnWidth = 480
            split.preferredPrimaryColumnWidth = SidebarWidth.saved
        }

        override func viewDidLayoutSubviews() {
            super.viewDidLayoutSubviews()
            // Keep the width you drag to.
            let w = view.bounds.width
            if set, w >= 260, w <= 480, abs(w - SidebarWidth.saved) >= 1 {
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
