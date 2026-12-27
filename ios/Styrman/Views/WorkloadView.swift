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

    var body: some View {
        List {
            if !connection.workloadSupported {
                Text("Workload is unavailable on this Mac.")
            } else if connection.state != .connected {
                Text("Not connected").foregroundStyle(Theme.textSecondary)
            } else if let snapshot = connection.workload.snapshot {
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
