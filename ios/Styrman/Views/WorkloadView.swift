import SwiftUI

struct WorkloadDestination: Identifiable {
    let connection: DaemonConnection
    var id: ObjectIdentifier { ObjectIdentifier(connection) }
}

struct WorkloadMachineCommands: Commands {
    let machines: Machines

    var body: some Commands {
        let eligible = machines.all.filter { $0.workloadSupported && $0.credentials != nil }
        if !eligible.isEmpty {
            CommandMenu("Machine") {
                ForEach(eligible, id: \.credentials?.deviceId) { connection in
                    if let id = connection.credentials?.deviceId {
                        Button(eligible.count == 1 ? "Workload" : "Workload · \(connection.host)") {
                            machines.perform(.showWorkload(id))
                        }
                    }
                }
            }
        }
    }
}

struct WorkloadSheet: View {
    let connection: DaemonConnection
    @Environment(\.dismiss) private var dismiss

    var body: some View {
        NavigationStack {
            WorkloadView(connection: connection)
                .toolbar {
                    ToolbarItem(placement: .cancellationAction) {
                        Button("Done") { dismiss() }
                    }
                }
        }
        .macRunSheetSize()
    }
}

private struct WorkloadView: View {
    let connection: DaemonConnection
    @State private var asking: MachineAsk?

    var body: some View {
        List {
            if !connection.workloadSupported {
                Text("Workload is unavailable on this Mac.")
            } else if connection.state != .connected {
                Text("Not connected").foregroundStyle(Theme.textSecondary)
            } else if let snapshot = connection.workload.snapshot {
                if let health = connection.machine.health {
                    MachineSection(health: health, connection: connection, asking: $asking)
                }
                if snapshot.paused || snapshot.autoHold != nil || snapshot.quietUntil != nil {
                    Section {
                        if snapshot.paused {
                            Label("Workload paused", systemImage: "pause.circle")
                        }
                        if let reason = snapshot.autoHold {
                            Label(reason, systemImage: "exclamationmark.triangle")
                        }
                        if let until = snapshot.quietUntil, !(snapshot.autoHold ?? "").hasPrefix("Quiet hours") {
                            Label("Quiet hours until \(until)", systemImage: "moon.zzz")
                        }
                        if let held = snapshot.quietHeldText {
                            Text(held)
                        }
                    }
                    .foregroundStyle(Theme.attention)
                }
                if !snapshot.running.isEmpty {
                    Section("Running") {
                        ForEach(snapshot.running) { item in row(item) }
                    }
                }
                if !snapshot.waiting.isEmpty {
                    Section("Waiting") {
                        ForEach(snapshot.waiting) { item in
                            row(item)
                                .contextMenu {
                                    Button("Run next", systemImage: "arrow.up.to.line") {
                                        connection.sendWorkloadAction(.workloadMoveFirst(id: item.id))
                                    }
                                    if snapshot.quietUntil != nil {
                                        Button("Run now", systemImage: "play") {
                                            connection.sendWorkloadAction(.workloadRunNow(id: item.id))
                                        }
                                    }
                                    Button("Cancel", systemImage: "xmark", role: .destructive) {
                                        connection.sendWorkloadAction(.workloadCancel(id: item.id))
                                    }
                                }
                        }
                    }
                }
                if snapshot.items.isEmpty {
                    Text("No running or waiting work").foregroundStyle(Theme.textSecondary)
                }
                Text("Other heavy processes: \(snapshot.otherHeavy)")
                    .foregroundStyle(Theme.textSecondary)
                if let bytes = snapshot.buildBytes {
                    Text("Build folders: \(String(format: "%.1f", Double(bytes) / 1e9)) GB")
                        .foregroundStyle(Theme.textSecondary)
                }
            } else if connection.workload.error == nil {
                ProgressView("Loading workload")
            }
            if let error = connection.workload.error {
                Text(error).foregroundStyle(Theme.error)
            }
        }
        .scrollContentBackground(.hidden)
        .background(Theme.canvas)
        .navigationTitle("Workload")
        .toolbar {
            if connection.state == .connected, let snapshot = connection.workload.snapshot {
                ToolbarItem(placement: .primaryAction) {
                    Button(snapshot.paused ? "Resume" : "Pause") {
                        connection.sendWorkloadAction(.workloadPause(paused: !snapshot.paused))
                    }
                }
            }
        }
        // On the list, not on the section: there every row would get its own.
        .confirmationDialog(asking?.title ?? "", isPresented: Binding(
            get: { asking != nil }, set: { if !$0 { asking = nil } }
        ), titleVisibility: .visible, presenting: asking) { ask in
            Button(ask.button, role: .destructive) { connection.sendMachineAction(ask.message) }
            Button("Cancel", role: .cancel) {}
        } message: { ask in
            Text(ask.detail)
        }
        .onChange(of: connection.machine.critical) { _, critical in
            // The Mac recovered while this was open: nothing is offered any more.
            if !critical { asking = nil }
        }
        .onAppear { connection.openWorkload() }
        .onDisappear { connection.closeWorkload() }
    }

    private func row(_ item: WorkloadItem) -> some View {
        HStack {
            VStack(alignment: .leading, spacing: Theme.Spacing.xs) {
                Text(item.label).foregroundStyle(Theme.textPrimary)
                Text(item.command ?? item.kind.label).font(.caption).foregroundStyle(Theme.textSecondary)
                if item.looksStuck, let idle = item.stuckMs {
                    Text("Looks stuck: no CPU for \(max(idle / 60_000, 1)) min")
                        .font(.caption)
                        .foregroundStyle(Theme.attention)
                    HStack {
                        Button("Stop it", role: .destructive) {
                            connection.sendWorkloadAction(.workloadStop(id: item.id))
                        }
                        Button("Keep waiting") {
                            connection.sendWorkloadAction(.workloadKeepWaiting(id: item.id))
                        }
                    }
                    .buttonStyle(.bordered)
                    .controlSize(.small)
                }
            }
            Spacer()
            Text(min(item.timeOrigin, .now), style: .timer)
                .monospacedDigit()
                .multilineTextAlignment(.trailing)
                .foregroundStyle(Theme.textSecondary)
        }
    }
}

/// What the owner is asked to confirm. The Mac checks each of them again and
/// leaves alone what is in use by then.
private enum MachineAsk {
    case helpers([MachineHealth.IdleHelper])
    case simulators([MachineHealth.Simulator])

    var title: String {
        switch self {
        case .helpers(let all): all.count == 1 ? "End 1 idle helper?" : "End \(all.count) idle helpers?"
        case .simulators(let all): all.count == 1 ? "Shut down 1 simulator?" : "Shut down \(all.count) simulators?"
        }
    }

    var button: String {
        switch self {
        case .helpers: "End"
        case .simulators: "Shut down"
        }
    }

    var detail: String {
        switch self {
        case .helpers(let all):
            "\(MachineHealth.listed(all.map(\.name))). They have nothing uncommitted, and stay in the list as finished."
        case .simulators(let all):
            "\(MachineHealth.listed(all.map(\.name))). Nothing has run in them for ten minutes."
        }
    }

    var message: ClientMsg {
        switch self {
        case .helpers(let all): .machineEndIdleHelpers(sessions: all.map(\.session))
        case .simulators(let all): .machineShutdownSimulators(simulators: all.map(\.udid))
        }
    }
}

/// How strained the Mac is, what causes it, and the two things the owner can do.
private struct MachineSection: View {
    let health: MachineHealth
    let connection: DaemonConnection
    @Binding var asking: MachineAsk?

    var body: some View {
        Section("This Mac") {
            VStack(alignment: .leading, spacing: Theme.Spacing.xs) {
                Label(health.title, systemImage: health.level == .ok ? "checkmark.circle" : "exclamationmark.triangle")
                    .foregroundStyle(tint)
                Text(health.numbers).font(.caption).foregroundStyle(Theme.textSecondary)
                if health.holding {
                    Text("Holding new builds until it recovers")
                        .font(.caption).foregroundStyle(Theme.textSecondary)
                }
            }
            Text("Agent sessions: \(health.sessions), \(health.idleSessions) idle")
                .foregroundStyle(Theme.textSecondary)
            if !health.offeredHelpers.isEmpty {
                Button("End idle helpers (\(health.offeredHelpers.count))", systemImage: "moon.zzz") {
                    asking = .helpers(health.offeredHelpers)
                }
                .disabled(connection.machine.pending)
            }
            if !health.simulators.isEmpty {
                Text("Booted simulators: \(health.simulators.count), \(health.idleSimulators.count) unused")
                    .foregroundStyle(Theme.textSecondary)
            }
            if !health.offeredSimulators.isEmpty {
                Button("Shut down idle simulators (\(health.offeredSimulators.count))", systemImage: "power") {
                    asking = .simulators(health.offeredSimulators)
                }
                .disabled(connection.machine.pending)
            }
            if connection.machine.pending {
                ProgressView()
            } else if let outcome = connection.machine.outcome {
                Text(outcome).font(.caption).foregroundStyle(Theme.textSecondary)
            }
            if !health.buildFolders.isEmpty {
                DisclosureGroup("Largest build folders") {
                    ForEach(health.buildFolders) { folder in
                        LabeledContent {
                            Text(MachineHealth.gigabytes(folder.bytes)).monospacedDigit()
                        } label: {
                            Text(folder.path).font(.caption)
                        }
                    }
                }
            }
            if !health.log.isEmpty {
                DisclosureGroup("Lately") {
                    ForEach(health.log, id: \.self) { entry in
                        VStack(alignment: .leading, spacing: Theme.Spacing.xs) {
                            Text(entry.text).font(.caption)
                            Text(Date(timeIntervalSince1970: Double(entry.atMs) / 1000), style: .time)
                                .font(.caption).foregroundStyle(Theme.textSecondary)
                        }
                    }
                }
            }
        }
    }

    private var tint: Color {
        switch health.level {
        case .ok: Theme.textPrimary
        case .strained: Theme.attention
        case .critical: Theme.error
        }
    }
}

/// In the session list while a Mac is critically strained. Opens its Workload.
struct MachineStrainBanner: View {
    /// Which Mac, when there are several.
    let host: String?
    let open: () -> Void

    var body: some View {
        Button(action: open) {
            Label(host.map { "\($0) is critically strained. Builds are held." }
                    ?? "Your Mac is critically strained. Builds are held.",
                  systemImage: "exclamationmark.triangle")
                .font(.footnote)
                .foregroundStyle(Theme.error)
                .frame(maxWidth: .infinity, alignment: .leading)
                .contentShape(.rect)
        }
        .buttonStyle(.plain)
        .accessibilityHint("Opens Workload")
    }
}
