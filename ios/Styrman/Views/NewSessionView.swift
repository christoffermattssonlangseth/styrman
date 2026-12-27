import SwiftUI

/// Start a new session on the Mac: pick an agent and a folder in your home directory.
/// It opens in a new cmux tab, already shared with this phone.
struct NewSessionView: View {
    @Environment(Machines.self) private var machines
    @Environment(\.dismiss) private var dismiss
    @State private var machine: DaemonConnection?
    @State private var agent: AgentKind?
    @State private var folder: String?
    @State private var firstMessage = ""
    @State private var compare: AgentKind?
    @State private var makeGoal = false
    @State private var worktree = false
    /// The task's size (nil: the agent's default model).
    @State private var size: TaskSize?
    @State private var browsing: String?
    @State private var newFolderName = ""
    @State private var askNewFolder = false
    @State private var showFiles = false
    /// Select the folder that the next listing is about (just created).
    @State private var selectNext = false
    @State private var checkoutCheck: Task<Void, Never>?
    @State private var checkoutWarning: String?
    /// From a `styrman://new` link: prefilled, never started by itself.
    @State private var linkResolved = false
    @State private var linkFolderUnknown = false
    @State private var linkAgentMissing = false
    /// The Mac's spelling of the linked folder, while the Mac checks where it really points.
    @State private var linkPendingDir: String?
    @State private var linkFolderChecked = false
    @State private var linkFolderMoved = false

    var prefillCurrentFolder = false

    var project: MachineProject?

    var link: NewSessionLink?

    init(prefillCurrentFolder: Bool = false, project: MachineProject? = nil,
         link: NewSessionLink? = nil, linkMachine: DaemonConnection? = nil) {
        self.prefillCurrentFolder = prefillCurrentFolder
        self.project = project
        self.link = link
        _machine = State(initialValue: project?.connection ?? linkMachine)
        _agent = State(initialValue: link?.agent)
        _firstMessage = State(initialValue: link?.prompt ?? "")
        _folder = State(initialValue: project?.project.root)
        _browsing = State(initialValue: project?.project.root)
    }

    private var connection: DaemonConnection { machine ?? machines.current }

    /// What the chosen size means for the chosen agent ("Claude starts on haiku, low effort").
    nonisolated static func sizeFooter(table: SizeTable, agent: AgentKind?, size: TaskSize?) -> String {
        guard let size else {
            return "Small: a lookup, a rename, a one-file fix. Medium: a feature in a few files. Large: design, a tricky bug, a wide refactor. Default: the agent's own model."
        }
        guard let agent, let sizes = table.agents.first(where: { $0.agent == agent }) else {
            return "The agent starts with the model and effort set for a \(size.rawValue) task (Settings › Model by task size)."
        }
        return "\(agent.displayName) starts on \(sizes.entry(size).label) (Settings › Model by task size)."
    }

    private var hasFirstMessage: Bool {
        !firstMessage.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
    }

    private var otherAgents: [AgentKind] {
        (connection.folders?.agents ?? []).filter { $0 != agent }
    }

    private var effectiveCompare: AgentKind? {
        guard hasFirstMessage, let compare, otherAgents.contains(compare) else { return nil }
        return compare
    }

    private var effectiveGoal: Bool {
        hasFirstMessage && (makeGoal || effectiveCompare != nil)
    }

    private var goalBinding: Binding<Bool> {
        Binding(
            get: { effectiveCompare != nil ? true : makeGoal },
            set: { makeGoal = $0 }
        )
    }

    private var machineSelection: Binding<ObjectIdentifier> {
        Binding(
            get: { ObjectIdentifier(connection) },
            set: { id in
                if let picked = machines.all.first(where: { ObjectIdentifier($0) == id }) {
                    selectMachine(picked)
                }
            }
        )
    }

    var body: some View {
        let listing = connection.folders
        NavigationStack {
            Form {
                if let link { linkBanner(link) }
                if machines.several {
                    Section("Machine") {
                        if machines.all.count > 3 {
                            Picker("Machine", selection: machineSelection) { machinePickerOptions }
                                .pickerStyle(.menu)
                        } else {
                            Picker("Machine", selection: machineSelection) { machinePickerOptions }
                                .pickerStyle(.segmented)
                                .listRowBackground(Color.clear)
                        }
                    }
                }

                Section("Agent") {
                    if let agents = listing?.agents, !agents.isEmpty {
                        Picker("Agent", selection: $agent) {
                            ForEach(agents, id: \.self) { a in Text(a.displayName).tag(Optional(a)) }
                        }
                        .pickerStyle(.segmented)
                        .listRowBackground(Color.clear)
                    } else if listing != nil {
                        Text("No agents are set up on the Mac. Run `styr setup` there.")
                            .font(.footnote).foregroundStyle(.secondary)
                    } else {
                        ProgressView()
                    }
                }

                // Only once the Mac has said it knows sizes (a daemon from before ignores it).
                if let table = connection.sizeTable {
                    Section {
                        Picker("Size", selection: $size) {
                            Text("Default").tag(TaskSize?.none)
                            ForEach(TaskSize.allCases) { s in Text(s.label).tag(Optional(s)) }
                        }
                        .pickerStyle(.segmented)
                        .listRowBackground(Color.clear)
                    } header: {
                        Text("Size")
                    } footer: {
                        Text(NewSessionView.sizeFooter(table: table, agent: agent, size: size))
                    }
                }

                Section("Folder") {
                    if connection.sessionBranchesSupported {
                        Toggle("Work in its own branch", isOn: $worktree)
                    }

                    if let folder, let listing {
                        Label(listing.display(folder), systemImage: "folder.fill")
                            .foregroundStyle(agent.map { Theme.color(for: $0) } ?? Theme.textPrimary)
                    } else {
                        Text("Choose a folder below").foregroundStyle(.secondary)
                    }
                }

                if let listing, !listing.recent.isEmpty, browsing == nil || browsing == listing.home {
                    Section("Recent") {
                        ForEach(listing.recent, id: \.self) { p in
                            folderRow(name: listing.display(p), path: p, repo: true, canOpen: false)
                        }
                    }
                }

                if let listing {
                    Section {
                        if let parent = listing.parent {
                            Button {
                                open(parent)
                            } label: {
                                Label("Up to \(listing.display(parent))", systemImage: "arrow.turn.left.up")
                            }
                        }
                        Button {
                            folder = listing.path
                        } label: {
                            Label("Use \(listing.display(listing.path))", systemImage: folder == listing.path ? "checkmark.circle.fill" : "circle")
                        }
                        PinProjectButton(path: listing.path, connection: connection)
                        ForEach(listing.entries) { e in
                            folderRow(name: e.name, path: e.path, repo: e.isRepo, canOpen: true)
                        }
                        Button {
                            newFolderName = ""
                            askNewFolder = true
                        } label: {
                            Label("New folder…", systemImage: "folder.badge.plus")
                        }
                    } header: {
                        HStack(spacing: 6) {
                            Text(listing.display(listing.path))
                            if let branch = listing.gitBranch {
                                Label(branch, systemImage: "arrow.triangle.branch")
                                    .labelStyle(.titleAndIcon)
                                    .font(.caption2.weight(.semibold))
                                    .padding(.horizontal, 6).padding(.vertical, 2)
                                    .background(.quaternary, in: Capsule())
                            }
                        }
                    }

                    // What's in this folder, to check it's the right one.
                    if !listing.files.isEmpty {
                        Section {
                            DisclosureGroup(isExpanded: $showFiles) {
                                ForEach(listing.files, id: \.self) { f in
                                    Label(f, systemImage: "doc")
                                        .font(.footnote).foregroundStyle(.secondary).lineLimit(1)
                                }
                                if listing.moreFiles {
                                    Text("…and more").font(.footnote).foregroundStyle(.tertiary)
                                }
                            } label: {
                                Text("\(listing.files.count)\(listing.moreFiles ? "+" : "") files in \(listing.display(listing.path))")
                                    .font(.footnote)
                            }
                        }
                    }
                }

                Section {
                    TextField("First message (optional)", text: $firstMessage, axis: .vertical)
                        .lineLimit(1...5)
                    if hasFirstMessage {
                        if !otherAgents.isEmpty {
                            Picker("Also run with", selection: $compare) {
                                Text("None").tag(AgentKind?.none)
                                ForEach(otherAgents, id: \.self) { other in
                                    Text(other.displayName).tag(Optional(other))
                                }
                            }
                            .pickerStyle(.menu)
                        }
                        Toggle("Make this the goal", isOn: goalBinding)
                            .disabled(effectiveCompare != nil)
                    }
                } footer: {
                    if let other = effectiveCompare {
                        Text("Both \(agent?.displayName ?? "agents") and \(other.displayName) get the same message \(worktree ? "in separate worktrees" : "in this folder"). The Goal brief (⋯ → Goal brief) shows their answers side by side.")
                    } else if effectiveGoal {
                        Text("Saves this message as the Goal brief (⋯ → Goal brief) and opens a new terminal on \(machines.several ? connection.host : "your Mac") running \(agent?.displayName ?? "the agent") in this folder.")
                    } else {
                        Text("Opens a new terminal on \(machines.several ? connection.host : "your Mac") (a cmux tab, or tmux or a Terminal window without cmux) running \(agent?.displayName ?? "the agent") in this folder, shared with this phone. Approvals work as usual.")
                    }
                }
            }
            .disabled(checkoutCheck != nil)
            .scrollContentBackground(.hidden)
            .background(Theme.canvas)
            .navigationTitle("New session")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Cancel") { dismiss() }
                        .keyboardShortcut(.cancelAction)
                }
                ToolbarItem(placement: .confirmationAction) {
                    Button("Start") {
                        prepareStart()
                    }
                    .disabled(agent == nil || folder == nil || connection.state != .connected || checkoutCheck != nil)
                    .keyboardShortcut(.defaultAction)
                }
            }
            .onAppear {
                if project == nil, prefillCurrentFolder {
                    machine = machines.shortcutConnection
                    folder = machines.shortcutFolder
                    if folder == "~" { folder = connection.folders?.home }
                }
                connection.listFolders(folder)
                connection.getSizes()
            }
            // A machine still connecting drops the request: ask again once it's there.
            .onChange(of: connection.state) { _, state in
                if state != .connected {
                    checkoutCheck?.cancel()
                    checkoutCheck = nil
                    checkoutWarning = nil
                }
                if state == .connected, project != nil || connection.folders == nil {
                    connection.listFolders(browsing)
                }
            }
            .onDisappear { checkoutCheck?.cancel() }
            .alert("Checkout in use", isPresented: Binding(
                get: { checkoutWarning != nil },
                set: { if !$0 { checkoutWarning = nil } }
            ), presenting: checkoutWarning) { _ in
                Button("Start anyway") { start(worktree: false) }
                if connection.sessionBranchesSupported {
                    Button("Start in its own branch") { start(worktree: true) }
                }
                Button("Cancel", role: .cancel) {}
            } message: { warning in
                Text(warning)
            }
            .onChange(of: listing?.path) { _, path in
                showFiles = false
                linkListingArrived(listing)
                if selectNext, let path { folder = path; selectNext = false }
                if prefillCurrentFolder, folder == nil { folder = listing?.home }
            }
            .projectErrors(on: [connection])
            .alert("New folder", isPresented: $askNewFolder) {
                TextField("Name", text: $newFolderName)
                    .textInputAutocapitalization(.never)
                Button("Create") {
                    if let parent = listing?.path, !newFolderName.trimmingCharacters(in: .whitespaces).isEmpty {
                        selectNext = true
                        connection.createFolder(in: parent, named: newFolderName)
                    }
                }
                Button("Cancel", role: .cancel) {}
            } message: {
                Text("Inside \(listing.map { $0.display($0.path) } ?? "~")")
            }
            .onChange(of: listing?.agents, initial: true) { _, agents in
                if agent == nil { agent = agents?.first }
                resolveLink(connection.folders)
                if let compare, !(agents ?? []).contains(compare) { self.compare = nil }
            }
            .onChange(of: agent) { _, newAgent in
                if compare == newAgent { compare = nil }
            }
            // A listing equal to the one shown (a symlink to the folder on screen) doesn't
            // change its path: the counter still tells the link check an answer came.
            .onChange(of: connection.foldersReceived) { _, _ in
                linkListingArrived(connection.folders)
            }
            // The pinned projects can arrive after the folder list: look again.
            .onChange(of: connection.projects) { _, _ in
                if linkFolderUnknown { checkLinkFolder(connection.folders) }
            }
        }
    }

    @ViewBuilder private func linkBanner(_ link: NewSessionLink) -> some View {
        Section {
            Label("Opened from a link", systemImage: "link")
            if let want = link.agent {
                LabeledContent("Agent", value: want.displayName)
                if linkAgentMissing {
                    Text("\(want.displayName) isn't set up on this Mac; pick another agent.")
                        .font(.footnote).foregroundStyle(Theme.error)
                }
            }
            if let dir = link.dir {
                LabeledContent("Folder", value: dir)
                if linkFolderUnknown {
                    Text("\(AppLinkFolder.unknownMessage), so it isn't selected. Choose a folder below.")
                        .font(.footnote).foregroundStyle(Theme.error)
                } else if linkFolderMoved {
                    Text("This folder points somewhere else on your Mac, so it isn't selected. Choose a folder below.")
                        .font(.footnote).foregroundStyle(Theme.error)
                } else if linkPendingDir != nil {
                    Text("Checking this folder with your Mac…").font(.footnote).foregroundStyle(.secondary)
                }
            }
            if let prompt = link.prompt {
                VStack(alignment: .leading, spacing: 4) {
                    Text("Prompt").font(.footnote).foregroundStyle(.secondary)
                    Text(prompt).textSelection(.enabled)
                }
            }
        } footer: {
            Text("Nothing has started. Check this, then press Start.")
        }
    }

    /// Once the Mac's folder list is here: check the agent, then the folder.
    private func resolveLink(_ listing: FolderListing?) {
        guard let link, let listing else { return }
        if !linkResolved {
            linkResolved = true
            if let want = link.agent, !listing.agents.contains(want) {
                linkAgentMissing = true
                agent = listing.agents.first
            }
        }
        checkLinkFolder(listing)
    }

    /// Select the link's folder only if the Mac already knows it (a recent folder, a pinned
    /// project or a session's folder; matched by canonical Unicode, not by the link's
    /// spelling), and only after the Mac has resolved it to the very same path (a symlink
    /// that points elsewhere is refused). The Mac's spelling is what gets sent.
    private func checkLinkFolder(_ listing: FolderListing?) {
        guard let link, let dir = link.dir, let listing, !linkFolderChecked || linkFolderUnknown else { return }
        let known = listing.recent + connection.projects.map(\.root) + connection.sessions.compactMap(\.cwd)
        guard let spelling = AppLinkFolder.match(dir, among: known) else {
            linkFolderUnknown = true
            return
        }
        linkFolderUnknown = false
        linkFolderChecked = true
        if AppLinkFolder.key(listing.path) == AppLinkFolder.key(spelling) {
            folder = listing.path
            browsing = listing.path
        } else {
            linkPendingDir = spelling
            connection.listFolders(spelling)
        }
    }

    /// The Mac's answer for the folder we asked it to resolve.
    private func linkListingArrived(_ listing: FolderListing?) {
        guard let pending = linkPendingDir, let listing else { return }
        let known = listing.recent + connection.projects.map(\.root) + connection.sessions.compactMap(\.cwd)
        linkPendingDir = nil
        if AppLinkFolder.accepted(resolved: listing.path, pending: pending, known: known) != nil {
            folder = listing.path
            browsing = listing.path
        } else {
            linkFolderMoved = true
        }
    }

    private func prepareStart() {
        guard checkoutCheck == nil, let folder else { return }
        if worktree {
            start(worktree: true)
            return
        }
        checkoutCheck = Task {
            let peers = await connection.checkoutPeers(beforeStartingIn: folder)
            guard !Task.isCancelled else { return }
            checkoutCheck = nil
            if let message = CheckoutWarning.message(for: peers) {
                checkoutWarning = message
            } else {
                start(worktree: false)
            }
        }
    }

    private func start(worktree: Bool) {
        if let agent, let folder,
           connection.startSession(agent: agent, cwd: folder, prompt: firstMessage,
                                   compare: effectiveCompare, goal: effectiveGoal,
                                   worktree: worktree, size: size) {
            dismiss()
        }
    }

    @ViewBuilder
    private var machinePickerOptions: some View {
        ForEach(machines.all.indices, id: \.self) { i in
            let m = machines.all[i]
            Text(m.host).tag(ObjectIdentifier(m))
        }
    }

    private func selectMachine(_ picked: DaemonConnection) {
        guard picked !== connection else { return }
        machine = picked
        machines.select(picked)
        folder = nil
        agent = picked.folders?.agents.first
        compare = nil
        makeGoal = false
        worktree = false
        browsing = nil
        showFiles = false
        selectNext = false
        connection.listFolders(nil)
    }

    private func open(_ path: String) {
        browsing = path
        connection.listFolders(path)
    }

    @ViewBuilder
    private func folderRow(name: String, path: String, repo: Bool, canOpen: Bool) -> some View {
        HStack {
            Button {
                folder = path
            } label: {
                HStack {
                    Image(systemName: folder == path ? "checkmark.circle.fill" : repo ? "shippingbox" : "folder")
                        .foregroundStyle(folder == path ? (agent.map { Theme.color(for: $0) } ?? .accentColor) : .secondary)
                        .frame(width: 22)
                    Text(name).foregroundStyle(.primary).lineLimit(1).truncationMode(.middle)
                }
            }
            .buttonStyle(.plain)
            Spacer()
            if canOpen {
                Button {
                    open(path)
                } label: {
                    Image(systemName: "chevron.right").foregroundStyle(.tertiary)
                }
                .buttonStyle(.borderless)
                .accessibilityLabel("Open \(name)")
            }
        }
    }
}
