import SwiftUI

struct SettingsView: View {
    @Environment(Machines.self) private var machines
    @Environment(\.dismiss) private var dismiss
    @State private var showRules = false
    @AppStorage(TerminalLook.key) private var terminalLook = TerminalLook.defaultOn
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
            .sheet(isPresented: $showRules) { RulesView() }
        #else
        NavigationStack {
            form
                .navigationTitle("Settings")
                .navigationBarTitleDisplayMode(.inline)
                .toolbar { ToolbarItem(placement: .confirmationAction) { Button("Done") { dismiss() } } }
                .sheet(isPresented: $showRules) { RulesView() }
        }
        #endif
    }

    private var form: some View {
        Form {
            ForEach(machines.all, id: \.credentials?.deviceId) { connection in
                MachineSettings(connection: connection, several: machines.several)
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
                        Label("Rules", systemImage: "list.bullet.rectangle")
                            .foregroundStyle(.primary)
                        Spacer()
                        Image(systemName: "chevron.right")
                            .font(.caption.weight(.semibold))
                            .foregroundStyle(.tertiary)
                    }
                }
            } footer: {
                Text("Standing instructions given to every agent Styrman starts or wraps. Rules apply from an agent's next start.")
            }
            Section {
                Toggle("Text first", isOn: $textFirst)
                Picker("Reply font", selection: $replyFont) {
                    ForEach(ReplyFont.allCases) { Text($0.label).tag($0) }
                }
            } footer: {
                Text("Your messages and the agents' answers, large. What an agent did in between (files read, edits, commands, its notes along the way) folds into one line under your message: tap it for every step.")
            }
            Section {
                Toggle("Terminal look", isOn: $terminalLook)
                if terminalLook {
                    Picker("Text size", selection: $terminalSize) {
                        ForEach(TerminalLook.Size.allCases) { Text($0.label).tag($0) }
                    }
                }
            } footer: {
                Text("Conversations look like the agents' own terminals: monospaced, each tool call on its own line, with each CLI's markers.")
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
    @Environment(\.dismiss) private var dismiss
    @State private var confirmForget = false
    @State private var notify = true
    @State private var notifyFinished = true

    var body: some View {
        Section {
            LabeledContent("Name", value: connection.host)
            LabeledContent("Address", value: connection.credentials?.wsURL.host() ?? "—")
            if connection.route == .localNetwork {
                LabeledContent("Connected", value: "Over Wi-Fi (Tailscale unreachable)")
            }
            LabeledContent("Status", value: statusText)
            Toggle("Notifications", isOn: $notify)
                .onChange(of: notify) { _, on in connection.notify = on }
            Toggle("When a turn finishes", isOn: $notifyFinished)
                .onChange(of: notifyFinished) { _, on in connection.notifyFinished = on }
                .disabled(!notify)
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
                Text("To revoke this phone from the Mac side, run `styr devices revoke`.")
            }
        }
        .onAppear {
            notify = connection.notify
            notifyFinished = connection.notifyFinished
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
