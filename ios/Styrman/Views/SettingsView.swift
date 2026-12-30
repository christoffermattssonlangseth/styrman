import SwiftUI

struct SettingsView: View {
    @Environment(Machines.self) private var machines
    @Environment(\.dismiss) private var dismiss
    @State private var showRules = false
    @State private var peopleMachine: DaemonConnection?
    @State private var reauthMachine: DaemonConnection?
    @AppStorage("approvalReminderMinutes") private var reminderMinutes = 3
    @AppStorage(ConversationStyle.workbenchKey) private var workbenchTerminalDefault = false
    @AppStorage(ConversationStyle.key) private var conversationStyle = ConversationStyle.defaultValue
    @AppStorage(TextFirst.key) private var textFirst = TextFirst.defaultOn
    @AppStorage(TerminalLook.sizeKey) private var terminalSize = TerminalLook.Size.standard
    @AppStorage(ReplyFont.key) private var replyFont = ReplyFont.defaultValue
    #if !targetEnvironment(macCatalyst)
    @State private var liveActivity = LiveActivities.shared.enabled
    #endif

    var body: some View {
        #if targetEnvironment(macCatalyst)
        form
            .formStyle(.grouped)
            .waitingSheet(isPresented: $showRules) { RulesView().macSheet(width: 560, height: 560) }
            .waitingSheet(item: $peopleMachine) { PeopleView(connection: $0).macSheet(width: 560, height: 560) }
            .waitingSheet(item: $reauthMachine) { ReauthSheet(connection: $0).macSheet(width: 460, height: 420) }
        #else
        NavigationStack {
            form
                .navigationTitle("Settings")
                .navigationBarTitleDisplayMode(.inline)
                .toolbar { ToolbarItem(placement: .confirmationAction) { Button("Done") { dismiss() } } }
                .waitingSheet(isPresented: $showRules) { RulesView() }
                .waitingSheet(item: $peopleMachine) { PeopleView(connection: $0) }
                .waitingSheet(item: $reauthMachine) { ReauthSheet(connection: $0) }
        }
        #endif
    }

    private var form: some View {
        Form {
            WorkbenchLayoutSetting()
            Stepper("Approval reminder: \(reminderMinutes) min", value: $reminderMinutes, in: 1...30)
                .onChange(of: reminderMinutes) { _, minutes in
                    for connection in machines.all { connection.reminderMinutes = minutes }
                }
            BundleFinishesSection()
            ForEach(machines.all, id: \.credentials?.deviceId) { connection in
                MachineSettings(
                    connection: connection,
                    several: machines.several,
                    onOpenPeople: { peopleMachine = connection },
                    onReauth: { reauthMachine = connection }
                )
            }
            Section {
                Button {
                    #if targetEnvironment(macCatalyst)
                    machines.adding = true
                    #else
                    dismiss()
                    // After Settings has gone: one sheet can't open while another closes.
                    Task {
                        try? await Task.sleep(for: .milliseconds(600))
                        machines.adding = true
                    }
                    #endif
                } label: {
                    Label("Add a machine…", systemImage: "plus")
                }
            }
            #if !targetEnvironment(macCatalyst)
            IconSettings()
            #endif
            Section {
                Picker("Order", selection: Binding(
                    get: { SessionOrder.shared.mode },
                    set: { SessionOrder.shared.mode = $0 }
                )) {
                    Text("By activity").tag(SessionOrder.Mode.byStatus)
                    Text("Fixed").tag(SessionOrder.Mode.fixed)
                }
            } header: {
                Text("Session list")
            } footer: {
                Text(SessionOrder.shared.mode == .byStatus
                     ? "Where something happened last goes on top; finished sessions move to Done."
                     : "One list in the order you choose: drag to rearrange (Arrange), or Move to top / bottom from a session's menu. New sessions start at the top.")
            }
            Section {
                Button {
                    showRules = true
                } label: {
                    HStack {
                        Label("Notes & rules", systemImage: "list.bullet.rectangle")
                            .foregroundStyle(.primary)
                        Spacer()
                        Image(systemName: "chevron.right")
                            .font(.caption.weight(.semibold))
                            .foregroundStyle(.tertiary)
                    }
                }
            } footer: {
                Text("Notes every agent Styrman starts or wraps is given, per repo and everywhere (agents suggest some), from its next start; and the rules that answer approvals.")
            }
            Section {
                Toggle("Text first", isOn: $textFirst)
                AppThemePicker()
                AppLookPicker()
                AppTextSizePicker()
                Picker("Reply font", selection: $replyFont) {
                    ForEach(ReplyFont.allCases) { Text($0.label).tag($0) }
                }
            } footer: {
                Text("Your messages and the agents' answers, large. What an agent did in between (files read, edits, commands, its notes along the way) folds into one line under your message: tap it for every step.")
            }
            LookExperimentsSection()
            Section {
                Picker("Conversation style", selection: $conversationStyle) {
                    ForEach(ConversationStyle.allCases) { Text($0.rawValue).tag($0) }
                }
                if SessionLayoutView.desktop {
                    Toggle("Terminal by default in Workbench", isOn: $workbenchTerminalDefault)
                }
                if conversationStyle == .terminal || (SessionLayoutView.desktop && workbenchTerminalDefault) {
                    Picker("Text size", selection: $terminalSize) {
                        ForEach(TerminalLook.Size.allCases) { Text($0.label).tag($0) }
                    }
                }
            } footer: {
                Text("Terminal uses monospaced prompts, plain replies, and shell-style tool output.")
            }
            VoiceSettings()
            #if !targetEnvironment(macCatalyst)
            Section {
                Toggle("Live Activity", isOn: $liveActivity)
                    .onChange(of: liveActivity) { _, on in
                        LiveActivities.shared.enabled = on
                        if on {
                            LiveActivities.shared.update(machines.current.sessions, host: machines.current.host)
                        }
                    }
            } footer: {
                VStack(alignment: .leading, spacing: 4) {
                    Text("Shows which agents are working or need you on the Lock Screen and in the Dynamic Island. When the app is closed, updates usually show agent, folder and status. To include command and reply previews in direct pushes, run `styr push details on` on your Mac. Previews may be visible on your Lock Screen.")
                    if machines.several {
                        Text("The Live Activity follows \(machines.current.host).")
                    }
                }
            }
            #endif
        }
        .scrollContentBackground(.hidden)
        .background(Theme.canvas)
    }
}

/// Keep notification choices and the forget confirmation with their machine.
private struct MachineSettings: View {
    let connection: DaemonConnection
    let several: Bool
    let onOpenPeople: () -> Void
    let onReauth: () -> Void
    @Environment(\.dismiss) private var dismiss
    @State private var confirmForget = false
    @State private var notify = true
    @State private var notifyFinished = true
    @State private var notifyChecks = "lead"
    @State private var showSizes = false
    @State private var showUsage = false
    @State private var showRouting = false

    var body: some View {
        Section {
            // Asked from the first row, not the Section: a Section's modifiers go to
            // every row, so scrolling would ask the Mac again for each one.
            LabeledContent("Name", value: connection.host)
                .onAppear { connection.getSizes() }
            LabeledContent("Address", value: connection.credentials?.wsURL.host() ?? "—")
            if connection.route == .localNetwork {
                LabeledContent("Connected", value: "Over Wi-Fi (Tailscale unreachable)")
            }
            LabeledContent("Status", value: statusText)
            if !connection.daemonHealthWarnings.isEmpty {
                Label(connection.daemonHealthWarnings.joined(separator: "\n"), systemImage: "exclamationmark.triangle.fill")
                    .font(.callout)
                    .foregroundStyle(Theme.attention)
                    .fixedSize(horizontal: false, vertical: true)
            }
            if connection.needsReauth {
                Button {
                    onReauth()
                } label: {
                    Label("Sign in again to keep using \(connection.host)", systemImage: "person.badge.key.fill")
                        .foregroundStyle(Theme.attention)
                }
            }
            if connection.teamModeSupported {
                Button {
                    onOpenPeople()
                } label: {
                    HStack {
                        Label("People", systemImage: "person.2")
                            .foregroundStyle(.primary)
                        Spacer()
                        if connection.isTeamOwner, !connection.adminRequests.isEmpty {
                            Text("\(connection.adminRequests.count)")
                                .font(.caption2.weight(.semibold)).monospacedDigit()
                                .foregroundStyle(Theme.attention)
                                .padding(.horizontal, 6).padding(.vertical, 2)
                                .background(Theme.attention.opacity(0.16), in: Capsule())
                        }
                        Image(systemName: "chevron.right")
                            .font(.caption.weight(.semibold))
                            .foregroundStyle(.tertiary)
                    }
                }
            }
            // Once the Mac has said it knows sizes.
            if connection.sizeTable != nil {
                Button {
                    showSizes = true
                } label: {
                    HStack {
                        Label("Model by task size", systemImage: "ruler")
                            .foregroundStyle(.primary)
                        Spacer()
                        Image(systemName: "chevron.right")
                            .font(.caption.weight(.semibold))
                            .foregroundStyle(.tertiary)
                    }
                }
                .waitingSheet(isPresented: $showSizes) {
                    #if targetEnvironment(macCatalyst)
                    SizeTableView(connection: connection).macSheet(width: 520, height: 600)
                    #else
                    SizeTableView(connection: connection)
                    #endif
                }
            }
            if connection.sizeTable != nil {
                Button {
                    showRouting = true
                } label: {
                    HStack {
                        Label("Routing", systemImage: "arrow.triangle.branch")
                            .foregroundStyle(.primary)
                        Spacer()
                        Image(systemName: "chevron.right")
                            .font(.caption.weight(.semibold))
                            .foregroundStyle(.tertiary)
                    }
                }
                .waitingSheet(isPresented: $showRouting) {
                    #if targetEnvironment(macCatalyst)
                    RoutingSheet(connection: connection).macSheet(width: 520, height: 640)
                    #else
                    RoutingSheet(connection: connection)
                    #endif
                }
                Button {
                    showUsage = true
                } label: {
                    HStack {
                        Label("Usage", systemImage: "chart.bar")
                            .foregroundStyle(.primary)
                        Spacer()
                        Image(systemName: "chevron.right")
                            .font(.caption.weight(.semibold))
                            .foregroundStyle(.tertiary)
                    }
                }
                .waitingSheet(isPresented: $showUsage) {
                    #if targetEnvironment(macCatalyst)
                    CostUsageSheet(connection: connection).macSheet(width: 520, height: 640)
                    #else
                    CostUsageSheet(connection: connection)
                    #endif
                }
            }
            // Owner only; the demo has no screen to show.
            if !connection.isDemo, !connection.teamModeSupported || connection.isTeamOwner {
                ScreenGlanceRow(connection: connection)
            }
            Toggle("Notifications", isOn: $notify)
                .onChange(of: notify) { _, on in connection.notify = on }
            Toggle("When a turn finishes", isOn: $notifyFinished)
                .onChange(of: notifyFinished) { _, on in connection.notifyFinished = on }
                .disabled(!notify)
            Picker("Notify when checks finish", selection: $notifyChecks) {
                Text("Lead's runs").tag("lead")
                Text("All sessions").tag("all")
                Text("Off").tag("off")
            }
            .onChange(of: notifyChecks) { _, new in
                // Showing the stored choice isn't choosing it.
                if new != connection.notifyChecks { connection.notifyChecks = new }
            }
            .disabled(!notify)
            PushLevelsRow(connection: connection, enabled: notify)
            if connection.autoFreshSettingsSupported, connection.autoFreshConfirmed {
                Toggle("Hand off automatically in new sessions", isOn: Binding(
                    get: { connection.autoFreshDefault },
                    set: { connection.setAutoFreshDefault($0) }))
                    .disabled(!connection.autoFreshCanEdit)
            }
            if connection.leadAnswersConfirmed {
                Toggle("Kapten answers helper questions", isOn: Binding(
                    get: { connection.leadAnswersEnabled },
                    set: { connection.setLeadAnswers($0) }))
                    .disabled(!connection.leadAnswersCanEdit)
            }
            Button(several ? "Forget \(connection.host)" : "Forget this Mac", role: .destructive) {
                confirmForget = true
            }
            .confirmationDialog("Forget \(connection.host)?", isPresented: $confirmForget, titleVisibility: .visible) {
                Button("Forget", role: .destructive) {
                    connection.forget()
                    dismiss()
                }
            }
        } header: {
            Text(connection.host)
        } footer: {
            VStack(alignment: .leading, spacing: 4) {
                Text(notify
                     ? (notifyFinished
                        ? "Approvals, errors, finished turns and newly shared sessions. Not for turns one agent asked of another."
                        : "Only when an agent needs your approval or stops with an error.")
                     : "No notifications from this Mac. Open the app to see what your agents are doing.")
                if connection.autoFreshSettingsSupported, connection.autoFreshConfirmed {
                    Text("New sessions hand off to a fresh agent by themselves when their context gets full (at \(Int(connection.autoFreshContextPercent.rounded()))%) and they are idle. Sessions already open keep their own setting; change one in its menu.")
                }
                Text("To revoke this phone from the Mac side, run `styr devices revoke`.")
            }
        }
        .onAppear {
            notify = connection.notify
            notifyFinished = connection.notifyFinished
            notifyChecks = connection.notifyChecks
        }
    }

    private var statusText: String {
        switch connection.state {
        case .connected: "Connected"
        case .connecting: "Connecting"
        case .offline: "Offline"
        case .unauthorized: "Not authorized"
        case .unpaired: "Not paired"
        }
    }
}
