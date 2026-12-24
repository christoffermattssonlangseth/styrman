import SwiftUI

/// Settings › "Bundle finishes for 30 minutes", on every connected Mac that can. Each Mac
/// sends its own pushes, so each says for itself whether it's bundling.
struct BundleFinishesSection: View {
    static let minutes = 30
    @Environment(Machines.self) private var machines
    /// Moved on when a bundle ends: that happens on the Mac, without a message.
    @State private var now = Date.now

    private func end(_ connection: DaemonConnection) -> Date? { connection.pushPlan?.bundleEnd(at: now) }

    var body: some View {
        let able = machines.all.filter { $0.pushPlan != nil }
        let running = able.contains { end($0) != nil }
        if !able.isEmpty {
            Section {
                Button {
                    for connection in able { connection.bundleFinishes(minutes: Self.minutes) }
                } label: {
                    Label(running ? "Bundle for \(Self.minutes) minutes from now" : "Bundle finishes for \(Self.minutes) minutes",
                          systemImage: "figure.walk")
                }
                .disabled(!able.contains { $0.state == .connected && $0.notify && $0.notifyFinished })
                .accessibilityIdentifier("bundle-finishes")
                .task(id: able.compactMap(end).min()) {
                    guard let next = able.compactMap(end).min() else { return }
                    try? await Task.sleep(for: .seconds(max(0, next.timeIntervalSinceNow) + 0.1))
                    if !Task.isCancelled { now = .now }
                }
                if running {
                    ForEach(able, id: \.credentials?.deviceId) { connection in
                        LabeledContent(machines.several ? connection.host : "Bundling") {
                            if let end = end(connection) {
                                Text("until \(end.formatted(date: .omitted, time: .shortened))")
                            } else {
                                Text(connection.state == .connected ? "Not bundling" : "Not connected")
                            }
                        }
                    }
                    Button("End now") {
                        for connection in able where end(connection) != nil { connection.bundleFinishes(minutes: 0) }
                    }
                }
            } footer: {
                Text("Finished turns stay in the Inbox, and one notification per Mac at the end counts the answers still waiting (none if nothing is). Approvals, questions, errors and sessions with Notify on every reply still come right away.")
            }
        }
    }
}

/// One Mac's row in Settings, once the Mac has said it knows levels.
struct PushLevelsRow: View {
    let connection: DaemonConnection
    let enabled: Bool
    @State private var shown = false

    var body: some View {
        if connection.pushPlan != nil {
            Button { shown = true } label: {
                HStack {
                    Label("When alerts come", systemImage: "bell.badge")
                        .foregroundStyle(.primary)
                    Spacer()
                    Image(systemName: "chevron.right")
                        .font(.caption.weight(.semibold))
                        .foregroundStyle(.tertiary)
                }
            }
            .disabled(!enabled)
            .waitingSheet(isPresented: $shown) {
                PushLevelsView(connection: connection).macSheet(width: 520, height: 640)
            }
        }
    }
}

/// Now, Round-up or Never for each kind of alert from one Mac, and the round-up times.
struct PushLevelsView: View {
    let connection: DaemonConnection
    @Environment(\.dismiss) private var dismiss

    /// Edited here and handed over once it settles, so a turning time wheel doesn't jump
    /// with each answer (the Mac sorts the times). The connection sees that it arrives.
    @State private var plan: PushPlan
    @State private var sent: PushPlan

    init(connection: DaemonConnection) {
        self.connection = connection
        let plan = connection.unconfirmedPushPlan ?? connection.pushPlan ?? PushPlan()
        _plan = State(initialValue: plan)
        _sent = State(initialValue: plan)
    }

    private func send() {
        guard plan != sent else { return }
        sent = plan
        connection.setPushLevels(plan)
    }

    private func time(_ index: Int) -> Binding<Date> {
        Binding {
            let minutes = plan.times.indices.contains(index) ? PushPlan.minutes(plan.times[index]) ?? 0 : 0
            return Calendar.current.date(bySettingHour: minutes / 60, minute: minutes % 60, second: 0, of: .now) ?? .now
        } set: { date in
            let c = Calendar.current.dateComponents([.hour, .minute], from: date)
            guard plan.times.indices.contains(index) else { return }
            plan.times[index] = PushPlan.time((c.hour ?? 0) * 60 + (c.minute ?? 0))
        }
    }

    var body: some View {
        NavigationStack {
            Form {
                Section {
                    ForEach(AlertKind.allCases) { kind in
                        let off = kind.needsFinishedSwitch && !connection.notifyFinished
                        Picker(kind.label, selection: Binding(
                            get: { plan.level(kind) },
                            set: { plan.set(kind, to: $0) }
                        )) {
                            ForEach(kind.levels) { Text($0.label).tag($0) }
                        }
                        .disabled(off)
                    }
                } footer: {
                    VStack(alignment: .leading, spacing: 4) {
                        Text("A round-up is one notification that counts what still needs you. Failed jobs and night runs, tasks that are due, and approvals that would time out first or that other agents wait for always come now. So do the replies of a session with Notify on every reply.")
                        if !connection.notifyFinished {
                            Text("“When a turn finishes” is off, so finished turns, newly shared sessions and night runs don't come at all.")
                        }
                    }
                }
                if plan.usesRoundUp {
                    Section {
                        ForEach(plan.times.indices, id: \.self) { index in
                            DatePicker("Round-up", selection: time(index), displayedComponents: .hourAndMinute)
                        }
                        .onDelete { plan.times.remove(atOffsets: $0) }
                        if plan.times.count < PushPlan.maxTimes {
                            Button("Add a time", systemImage: "plus") {
                                if let next = plan.nextFreeTime { plan.times.append(next) }
                            }
                        }
                    } header: {
                        Text("Round-up times")
                    } footer: {
                        Text(plan.times.isEmpty
                             ? "Without a time there is no round-up: these alerts come now."
                             : "By \(connection.host.isEmpty ? "the Mac" : connection.host)'s clock. Nothing is sent when nothing needs you. Swipe to remove a time.")
                    }
                }
            }
            .scrollContentBackground(.hidden)
            .background(Theme.canvas)
            .disabled(connection.state != .connected)
            .task(id: plan) {
                do { try await Task.sleep(for: .milliseconds(500)) } catch { return }
                send()
            }
            .onDisappear { send() }
            .navigationTitle(connection.host.isEmpty ? "When alerts come" : "Alerts from \(connection.host)")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar { ToolbarItem(placement: .confirmationAction) { Button("Done") { dismiss() } } }
        }
    }
}
