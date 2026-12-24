import SwiftUI

/// Native macOS Inbox view (Places → Inbox).
struct MacInboxView: View {
    @Environment(Machines.self) private var machines
    @Environment(MacAppState.self) private var appState
    @State private var selectedJob: JobRun?
    @State private var selectedJobConnection: DaemonConnection?
    /// The last Done tap, offered for Undo for a few seconds.
    @State private var lastDone: (session: String, turnMs: Int64, title: String, connection: DaemonConnection)?

    private var waiting: [(DaemonConnection, SessionSummary)] {
        var rows: [(DaemonConnection, SessionSummary)] = []
        for conn in machines.all where conn.state == .connected {
            for s in conn.sessions where s.status == .needsApproval || s.status == .waiting || s.status == .error {
                // Done on any device clears a finished answer, never a pending decision.
                if s.status == .waiting, let mark = conn.doneMarks[s.id],
                   conn.existingTimeline(for: s.id)?.openPermissions.isEmpty != false,
                   DoneRule.hides(turnMs: mark.turnMs, failedRun: mark.failedRun, session: s) { continue }
                rows.append((conn, s))
            }
        }
        return rows.sorted { a, b in
            let pa = a.1.status == .needsApproval ? 0 : 1
            let pb = b.1.status == .needsApproval ? 0 : 1
            if pa != pb { return pa < pb }
            if pa == 0 && a.1.waitingOn.count != b.1.waitingOn.count {
                return a.1.waitingOn.count > b.1.waitingOn.count
            }
            return a.1.updatedMs > b.1.updatedMs
        }
    }

    var body: some View {
        let catchUpInbox = machines.catchUpInbox
        let shipInbox = machines.shipInbox
        ScrollView {
            VStack(alignment: .leading, spacing: 14) {
                if let done = lastDone {
                    HStack {
                        Text("Marked \(done.title) done").font(.callout)
                        Button("Undo") {
                            done.connection.undoDone(session: done.session, turnMs: done.turnMs)
                            lastDone = nil
                        }
                        .controlSize(.small)
                    }
                    .task(id: done.session + String(done.turnMs)) {
                        try? await Task.sleep(for: .seconds(6))
                        if !Task.isCancelled { lastDone = nil }
                    }
                }
                ForEach(catchUpInbox, id: \.key) { entry in
                    CatchUpCard(summary: entry.summary, connection: entry.connection,
                                machine: machines.several ? entry.connection.host : nil) { id in
                        machines.request(id, on: entry.connection)
                    }
                    .id(entry.summary.untilMs)
                }
                ForEach(shipInbox, id: \.key) { entry in
                    ShipCard(card: entry.card, connection: entry.connection,
                             machine: machines.several ? entry.connection.host : nil)
                }
                ForEach(machines.branchInbox, id: \.key) { entry in
                    let title = "\(entry.branch.agent.displayName) in \(entry.branch.repoName): its branch is ready"
                    VStack(alignment: .leading, spacing: 4) {
                        if !Theme.selected.isCode { Text(title).font(.headline) }
                        SessionBranchBar(sessionId: entry.branch.session).environment(entry.connection)
                    }
                    .codeCard(title: title)
                }
                ForEach(machines.jobInbox, id: \.key) { entry in
                    Button {
                        selectedJobConnection = entry.connection
                        selectedJob = entry.run
                    } label: {
                        JobRunRow(run: entry.run, machine: machines.several ? entry.connection.host : nil, inboxCard: true)
                            .padding(Theme.Spacing.lg)
                            .background(Theme.surface, in: RoundedRectangle(cornerRadius: Theme.Radius.control))
                            .codeOutline(title: entry.run.rowTitle)
                    }
                    .buttonStyle(.plain)
                }
                MacTaskSection()
                if catchUpInbox.isEmpty && shipInbox.isEmpty && waiting.isEmpty && machines.branchInbox.isEmpty && machines.jobInbox.isEmpty
                    && machines.openTasks.isEmpty && machines.closedTasks.isEmpty {
                    ContentUnavailableView(
                        "All Caught Up",
                        systemImage: "checkmark.circle",
                        description: Text("Open approvals and agents waiting for your reply appear here.")
                    )
                    .padding(.top, 60)
                } else {
                    ForEach(waiting, id: \.1.id) { conn, session in
                        let tl = conn.existingTimeline(for: session.id)
                        VStack(alignment: .leading, spacing: 10) {
                            HStack(spacing: 8) {
                                AgentSquareAvatar(agent: session.agent, size: 24, radius: 6)
                                VStack(alignment: .leading, spacing: 1) {
                                    if !Theme.selected.isCode {
                                        Text(session.name ?? session.repoName)
                                            .font(.headline)
                                    }
                                    Text("\(session.agent.displayName) · \(conn.host.isEmpty ? "Mac" : conn.host)")
                                        .font(.caption)
                                        .foregroundStyle(.secondary)
                                }
                                Spacer()
                                if session.status == .waiting, tl?.openPermissions.isEmpty != false {
                                    Button("Done") {
                                        let turn = session.doneTurnMs
                                        conn.markDone(session: session.id, turnMs: turn,
                                                      failedRun: DoneRule.failedRun(of: session))
                                        lastDone = (session.id, turn, session.name ?? session.repoName, conn)
                                    }
                                    .buttonStyle(.bordered)
                                    .controlSize(.small)
                                }
                                Button("Open") {
                                    appState.selection = .session(session.id)
                                }
                                .buttonStyle(.bordered)
                                .controlSize(.small)
                            }

                            InboxUnblocks(waitingOn: session.waitingOn, connection: conn) { id in
                                appState.selection = .session(id)
                            }

                            if let perm = tl?.openPermissions.last {
                                MacApprovalCard(item: perm, sessionId: session.id, cwd: session.cwd, helperBanner: nil)
                                    .environment(conn)
                            } else if let tl, let reply = latestReply(tl) {
                                ReplyText(raw: reply, selectable: true)
                                    .lineLimit(5)
                            }
                        }
                        .padding(14)
                        .background(Theme.surface, in: RoundedRectangle(cornerRadius: Theme.selected.radius(10), style: .continuous))
                        .overlay {
                            if !Theme.selected.isCode {
                                RoundedRectangle(cornerRadius: 10, style: .continuous)
                                    .strokeBorder(Color(nsColor: .separatorColor), lineWidth: 1)
                            }
                        }
                        .codeOutline(title: session.name ?? session.repoName)
                        .onAppear { _ = conn.timeline(for: session.id) }
                    }
                }
            }
            .padding(20)
            .frame(maxWidth: 820, alignment: .leading)
            .frame(maxWidth: .infinity)
        }
        .background(Color(nsColor: .textBackgroundColor))
        .modifier(ShipFeed())
        .waitingSheet(item: $selectedJob) { run in
            if let connection = selectedJobConnection {
                JobRunSheet(connection: connection, runId: run.id, initialRun: run) { id, connection in
                    selectedJob = nil
                    machines.request(id, on: connection)
                }
            }
        }
    }

    private func latestReply(_ tl: SessionTimeline) -> String? {
        for item in tl.items.reversed() {
            if case .assistant(_, let text, _) = item { return text }
        }
        return nil
    }
}

/// Native macOS Command view (Places → Command): pick an active agent and send directly.
struct MacCommandView: View {
    @Environment(Machines.self) private var machines
    @Environment(MacAppState.self) private var appState
    @State private var selectedId: String?
    @State private var prompt = ""

    private var active: [SessionSummary] {
        machines.sessions.filter { $0.status != .done && $0.acceptsPrompts }
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 16) {
            if active.isEmpty {
                ContentUnavailableView(
                    "No Active Agents",
                    systemImage: "sparkles",
                    description: Text("Start a session with ⌘N or share one with /styr.")
                )
            } else {
                Picker("Target Agent", selection: Binding(
                    get: { selectedId ?? active.first?.id ?? "" },
                    set: { selectedId = $0 }
                )) {
                    ForEach(active) { s in
                        Text("\(s.name ?? s.repoName) (\(s.agent.displayName))").tag(s.id)
                    }
                }
                .pickerStyle(.menu)
                .frame(maxWidth: 360)

                HStack(spacing: 8) {
                    TextField("Send a command to the selected agent…", text: $prompt)
                        .textFieldStyle(.roundedBorder)
                        .onSubmit { send() }
                    Button("Send") { send() }
                        .buttonStyle(.borderedProminent)
                        .disabled(prompt.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                }

                Divider()

                LazyVGrid(columns: [GridItem(.adaptive(minimum: 220), spacing: 12)], spacing: 12) {
                    ForEach(active) { s in
                        let picked = (selectedId ?? active.first?.id) == s.id
                        Button {
                            selectedId = s.id
                        } label: {
                            HStack(spacing: 8) {
                                AgentSquareAvatar(agent: s.agent, size: 26, radius: 6)
                                VStack(alignment: .leading, spacing: 2) {
                                    Text(s.name ?? s.repoName)
                                        .font(.callout.weight(.medium))
                                        .lineLimit(1)
                                    HStack(spacing: 4) {
                                        Circle().fill(MacHelpers.statusDotColor(s.status)).frame(width: 6, height: 6)
                                        Text(MacHelpers.statusShortText(s))
                                            .font(.caption)
                                            .foregroundStyle(.secondary)
                                            .lineLimit(1)
                                    }
                                }
                                Spacer()
                            }
                            .padding(10)
                            .background(picked ? Color.accentColor.opacity(0.14) : Theme.surface,
                                        in: RoundedRectangle(cornerRadius: 8))
                            .overlay(
                                RoundedRectangle(cornerRadius: 8)
                                    .strokeBorder(picked ? Color.accentColor : Color(nsColor: .separatorColor), lineWidth: 1)
                            )
                        }
                        .buttonStyle(.plain)
                        .simultaneousGesture(TapGesture(count: 2).onEnded {
                            appState.selection = .session(s.id)
                        })
                    }
                }
                Spacer()
            }
        }
        .padding(20)
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
        .background(Color(nsColor: .textBackgroundColor))
    }

    private func send() {
        let target = selectedId ?? active.first?.id
        let trimmed = prompt.trimmingCharacters(in: .whitespacesAndNewlines)
        guard let target, !trimmed.isEmpty else { return }
        if machines.connection(for: target).sendPrompt(session: target, text: trimmed) {
            prompt = ""
        }
    }
}

/// Native macOS Pipeline view (Places → Pipeline).
struct MacPipelineView: View {
    @Environment(Machines.self) private var machines

    var body: some View {
        let tasks = machines.current.tasks
        List {
            if tasks.isEmpty {
                ContentUnavailableView(
                    "Pipeline is Empty",
                    systemImage: "checklist",
                    description: Text("Queued tasks for worker agents appear here.")
                )
            } else {
                ForEach(tasks) { t in
                    VStack(alignment: .leading, spacing: 4) {
                        Text(t.text).font(.body)
                        HStack(spacing: 8) {
                            Text((t.folder as NSString).lastPathComponent)
                                .font(.caption)
                                .foregroundStyle(.secondary)
                            Text(t.state.rawValue.capitalized)
                                .font(.caption)
                                .foregroundStyle(.secondary)
                        }
                    }
                    .padding(.vertical, 2)
                }
            }
        }
        .onAppear { machines.current.listTasks() }
    }
}

/// Native macOS New Session sheet (⌘N).
struct MacNewSessionSheet: View {
    @Environment(Machines.self) private var machines
    @Environment(\.dismiss) private var dismiss
    @State private var selectedMachine: DaemonConnection?
    @State private var agent: AgentKind?
    @State private var folder: String?
    @State private var prompt = ""
    @State private var worktree = false
    @State private var size: TaskSize?
    var project: MachineProject?

    init(project: MachineProject? = nil) {
        self.project = project
        _selectedMachine = State(initialValue: project?.connection)
        _folder = State(initialValue: project?.project.root)
    }

    private var conn: DaemonConnection { selectedMachine ?? machines.current }

    var body: some View {
        let listing = conn.folders
        VStack(alignment: .leading, spacing: 14) {
            Text("New Session")
                .font(.headline)

            Form {
                if let agents = listing?.agents, !agents.isEmpty {
                    Picker("Agent", selection: $agent) {
                        ForEach(agents, id: \.self) { a in
                            Text(a.displayName).tag(Optional(a))
                        }
                    }
                    .pickerStyle(.segmented)
                } else {
                    ProgressView("Loading agents…")
                        .controlSize(.small)
                }

                if let listing {
                    Picker("Folder", selection: $folder) {
                        Text("Choose a folder…").tag(Optional<String>.none)
                        ForEach(Array(Set(listing.recent + [folder].compactMap { $0 })).sorted(), id: \.self) { path in
                            Text(listing.display(path)).tag(Optional(path))
                        }
                    }
                }

                if conn.sessionBranchesSupported {
                    Toggle("Work in its own branch", isOn: $worktree)
                }
                if conn.sizeTable != nil {
                    Picker("Size", selection: $size) {
                        Text("Default").tag(TaskSize?.none)
                        ForEach(TaskSize.allCases) { s in Text(s.label).tag(Optional(s)) }
                    }
                    .help("Picks the agent's model and effort (Settings › Model by task size on the phone; styr config sizes on the Mac)")
                }
                TextField("First message (optional)", text: $prompt, axis: .vertical)
                    .lineLimit(2...4)
            }
            .formStyle(.grouped)

            HStack {
                Spacer()
                Button("Cancel") { dismiss() }
                    .keyboardShortcut(.cancelAction)
                Button("Start") {
                    if let agent, let folder,
                       conn.startSession(agent: agent, cwd: folder, prompt: prompt, worktree: worktree, size: size) {
                        dismiss()
                    }
                }
                .buttonStyle(.borderedProminent)
                .disabled(agent == nil || folder == nil || conn.state != .connected)
                .keyboardShortcut(.defaultAction)
            }
        }
        .padding(20)
        .frame(width: 460, height: 360)
        .onAppear {
            if project == nil {
                selectedMachine = machines.shortcutConnection
                folder = machines.shortcutFolder
            }
            if folder == "~" { folder = conn.folders?.home }
            conn.listFolders(folder)
            conn.getSizes()
            if agent == nil { agent = conn.folders?.agents.first }
            if folder == nil { folder = conn.folders?.home }
        }
        .onChange(of: conn.state) { _, state in
            if state == .connected, project != nil {
                conn.listFolders(folder)
                conn.getSizes()
            }
        }
        .onChange(of: listing?.agents) { _, agents in
            if agent == nil { agent = agents?.first }
        }
        .onChange(of: listing?.home) { _, home in
            if folder == nil { folder = home }
        }
    }
}

/// Native macOS Usage sheet.
struct MacUsageSheet: View {
    @Environment(DaemonConnection.self) private var connection
    @Environment(\.dismiss) private var dismiss

    var body: some View {
        VStack(spacing: 0) {
            HStack {
                Text("Usage Limits").font(.headline)
                Spacer()
                Button("Done") { dismiss() }
                    .keyboardShortcut(.cancelAction)
            }
            .padding()
            Divider()
            ScrollView {
                VStack(alignment: .leading, spacing: 12) {
                    if !connection.usageStarts.isEmpty {
                        GroupBox("Queued starts and decisions") {
                            ForEach(connection.usageStarts) { start in
                                UsageStartRow(start: start) { connection.decideUsageStart(start.id, choice: $0) }
                            }
                        }
                    }
                    if let budget = connection.budget {
                        ForEach(budget.agents) { agent in
                            GroupBox(agent.name) {
                                VStack(alignment: .leading, spacing: 8) {
                                    if let out = agent.out {
                                        Text(out.message).foregroundStyle(.red)
                                        Text(readingNote(out.source, at: out.seenAtMs)).font(.caption)
                                    }
                                    if let probe = agent.probeOkMs {
                                        Text(readingNote("Probe succeeded", at: probe)).font(.caption)
                                    }
                                    ForEach(agent.windows, id: \.kind) { window in
                                        let reset = window.resetsAtMs
                                        let expired = reset.map { $0 <= Int64(Date.now.timeIntervalSince1970 * 1000) && window.observedAtMs < $0 } ?? false
                                        let used = expired ? 0.0 : window.usedFraction
                                        HStack {
                                            Text(window.kind)
                                            Spacer()
                                            Text("\(Int((used * 100).rounded()))% used").monospacedDigit()
                                        }
                                        ProgressView(value: min(max(used, 0), 1))
                                        Text(readingNote(expired ? "assumed" : window.source,
                                                         at: expired ? (reset ?? window.observedAtMs) : window.observedAtMs))
                                            .font(.caption).foregroundStyle(.secondary)
                                    }
                                    if agent.out == nil && agent.windows.isEmpty && agent.probeOkMs == nil {
                                        Text("Usage unknown").foregroundStyle(.secondary)
                                    }
                                }
                                .padding(4)
                            }
                        }
                    } else if let providers = connection.usage, !providers.isEmpty {
                        ForEach(providers) { provider in
                            GroupBox(provider.name) {
                                VStack(alignment: .leading, spacing: 8) {
                                    ForEach(provider.windows, id: \.title) { window in
                                        HStack {
                                            Text(window.title)
                                            Spacer()
                                            Text("\(Int((window.usedFraction * 100).rounded()))% used").monospacedDigit()
                                        }
                                        ProgressView(value: min(max(window.usedFraction, 0), 1))
                                    }
                                    Text(readingNote("Karv", at: provider.observedAtMs)).font(.caption)
                                }
                            }
                        }
                    } else {
                        ContentUnavailableView("No Usage Data", systemImage: "chart.bar")
                            .padding(.top, 40)
                    }
                }
                .padding()
            }
        }
        .frame(width: 460, height: 420)
        .onAppear { connection.refreshUsage() }
    }

    private func readingNote(_ source: String, at ms: Int64) -> String {
        let date = Date(timeIntervalSince1970: Double(ms) / 1000)
        return "\(source) · \(date.formatted(.relative(presentation: .named)))"
    }
}

/// Native macOS Changes sheet reusing DiffView.
struct MacChangesSheet: View {
    @Environment(DaemonConnection.self) private var connection
    @Environment(\.dismiss) private var dismiss
    let sessionId: String
    let cwd: String?

    var body: some View {
        let change = connection.changes[sessionId]
        VStack(spacing: 0) {
            HStack {
                Text("Uncommitted Changes").font(.headline)
                Spacer()
                Button {
                    connection.getChanges(sessionId)
                } label: {
                    Image(systemName: "arrow.clockwise")
                }
                .buttonStyle(.borderless)
                Button("Done") { dismiss() }
                    .keyboardShortcut(.cancelAction)
            }
            .padding()
            Divider()
            SessionBranchBar(sessionId: sessionId)
            ScrollView {
                VStack(alignment: .leading, spacing: 12) {
                    if let files = change?.files, !files.isEmpty {
                        ForEach(files, id: \.path) { file in
                            VStack(alignment: .leading, spacing: 6) {
                                HStack {
                                    Text(file.path)
                                        .font(.system(.callout, design: .monospaced).weight(.medium))
                                    Spacer()
                                    Text("+\(file.added) -\(file.removed)")
                                        .font(.caption)
                                        .monospacedDigit()
                                        .foregroundStyle(.secondary)
                                }
                                DiffPreview(diffs: [file], cwd: cwd, maxLines: 40)
                            }
                            .padding(10)
                            .background(Theme.surface, in: RoundedRectangle(cornerRadius: 8))
                        }
                    } else {
                        ContentUnavailableView(
                            "No Uncommitted Changes",
                            systemImage: "checkmark.circle",
                            description: Text("The working tree is clean.")
                        )
                        .padding(.top, 40)
                    }
                }
                .padding()
            }
        }
        .frame(minWidth: 580, idealWidth: 680, minHeight: 440, idealHeight: 540)
        .onAppear {
            connection.getChanges(sessionId)
            if connection.session(sessionId)?.ownBranch != nil { connection.getSessionBranches() }
        }
    }
}

/// Native macOS Goal Brief sheet.
struct MacBriefSheet: View {
    @Environment(DaemonConnection.self) private var connection
    @Environment(\.dismiss) private var dismiss
    let sessionId: String

    private var leadId: String {
        connection.sessions.first { $0.id == sessionId }?.helperOf ?? sessionId
    }

    var body: some View {
        let brief = connection.briefs[leadId]
        VStack(alignment: .leading, spacing: 12) {
            HStack {
                Text("Goal Brief").font(.headline)
                if let rev = brief?.rev {
                    Text("rev \(rev)").font(.caption).foregroundStyle(.secondary)
                }
                Spacer()
                Button("Done") { dismiss() }
                    .keyboardShortcut(.cancelAction)
            }
            Divider()
            ScrollView {
                if let text = brief?.text, !text.isEmpty {
                    ReplyText(raw: text, selectable: true)
                        .frame(maxWidth: .infinity, alignment: .leading)
                } else {
                    ContentUnavailableView(
                        "No Goal Brief",
                        systemImage: "scope",
                        description: Text("This session doesn't have a shared goal brief yet.")
                    )
                    .padding(.top, 40)
                }
            }
        }
        .padding(20)
        .frame(width: 520, height: 400)
    }
}
