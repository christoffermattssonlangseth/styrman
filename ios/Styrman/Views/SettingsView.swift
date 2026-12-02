import SwiftUI

struct SettingsView: View {
    @Environment(Machines.self) private var machines
    @Environment(\.dismiss) private var dismiss
    @State private var liveActivity = LiveActivities.shared.enabled

    var body: some View {
        NavigationStack {
            Form {
                ForEach(machines.all, id: \.credentials?.deviceId) { connection in
                    MachineSettings(connection: connection, several: machines.several)
                }
                Section {
                    Button {
                        dismiss()
                        // After Settings has gone: one sheet can't open while another closes.
                        Task {
                            try? await Task.sleep(for: .milliseconds(600))
                            machines.adding = true
                        }
                    } label: {
                        Label("Add a machine…", systemImage: "plus")
                    }
                }
                IconSettings()
                VoiceSettings()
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
            }
            .navigationTitle("Settings")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar { ToolbarItem(placement: .confirmationAction) { Button("Done") { dismiss() } } }
        }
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
