import SwiftUI

/// Native macOS Settings window (⌘,) with standard tabs.
struct MacSettingsView: View {
    @Environment(Machines.self) private var machines
    @AppStorage("approvalReminderMinutes") private var reminderMinutes = 3
    @AppStorage("globalTerminalHotKey") private var hotkeyChoice = GlobalTerminalHotKey.Choice.optionSpace.rawValue
    @AppStorage(TextFirst.key) private var textFirst = TextFirst.defaultOn
    @AppStorage(ReplyFont.key) private var replyFont = ReplyFont.defaultValue
    @AppStorage(ConversationStyle.key) private var conversationStyle = ConversationStyle.defaultValue
    @AppStorage(TerminalLook.sizeKey) private var terminalSize = TerminalLook.Size.standard

    var body: some View {
        TabView {
            Form {
                Stepper("Approval reminder: \(reminderMinutes) min", value: $reminderMinutes, in: 1...30)
                    .onChange(of: reminderMinutes) { _, minutes in
                        for connection in machines.all { connection.reminderMinutes = minutes }
                    }
                Picker("Session order", selection: Binding(
                    get: { SessionOrder.shared.mode },
                    set: { SessionOrder.shared.mode = $0 }
                )) {
                    Text("By activity").tag(SessionOrder.Mode.byStatus)
                    Text("Fixed").tag(SessionOrder.Mode.fixed)
                }
                Toggle("Text first (fold tool steps)", isOn: $textFirst)
                Picker("Global terminal shortcut", selection: $hotkeyChoice) {
                    ForEach(GlobalTerminalHotKey.Choice.allCases, id: \.rawValue) { choice in
                        Text(choice.rawValue).tag(choice.rawValue)
                    }
                }
                Text("Works while Styrman for Mac is running. No Accessibility permission required.")
                    .font(.caption).foregroundStyle(.secondary)
            }
            .formStyle(.grouped)
            .tabItem {
                Label("General", systemImage: "gearshape")
            }

            Form {
                AppThemePicker()
                Picker("Reply font", selection: $replyFont) {
                    ForEach(ReplyFont.allCases) { Text($0.label).tag($0) }
                }
                Picker("Conversation style", selection: $conversationStyle) {
                    ForEach(ConversationStyle.allCases) { Text($0.rawValue).tag($0) }
                }
                if conversationStyle == .terminal {
                    Picker("Terminal text size", selection: $terminalSize) {
                        ForEach(TerminalLook.Size.allCases) { Text($0.label).tag($0) }
                    }
                }
            }
            .formStyle(.grouped)
            .tabItem {
                Label("Appearance", systemImage: "textformat")
            }

            Form {
                Section("Paired Machines") {
                    if machines.all.isEmpty {
                        Text("No machines paired yet.")
                            .foregroundStyle(.secondary)
                    } else {
                        ForEach(machines.all, id: \.credentials?.deviceId) { conn in
                            HStack {
                                Circle()
                                    .fill(conn.state == .connected ? Theme.live : (conn.troubled ? Theme.error : .secondary))
                                    .frame(width: 8, height: 8)
                                VStack(alignment: .leading, spacing: 2) {
                                    Text(conn.host.isEmpty ? "Mac" : conn.host)
                                        .font(.body.weight(.medium))
                                    Text(conn.state == .connected ? "Connected" : "Disconnected")
                                        .font(.caption)
                                        .foregroundStyle(.secondary)
                                }
                                Spacer()
                                Button("Reconnect") { conn.retryNow() }
                                    .buttonStyle(.bordered)
                                    .controlSize(.small)
                            }
                            if conn.state == .connected, conn.autoFreshSettingsSupported, conn.autoFreshConfirmed {
                                Toggle("Hand off automatically in new sessions", isOn: Binding(
                                    get: { conn.autoFreshDefault },
                                    set: { conn.setAutoFreshDefault($0) }))
                                    .disabled(!conn.autoFreshCanEdit)
                                Text("New sessions only, at \(Int(conn.autoFreshContextPercent.rounded()))% context when idle. Open sessions keep their own setting.")
                                    .font(.caption)
                                    .foregroundStyle(.secondary)
                            }
                        }
                    }
                }
                Section {
                    Button("Add a Machine…") {
                        machines.adding = true
                    }
                }
            }
            .formStyle(.grouped)
            .tabItem {
                Label("Machines", systemImage: "desktopcomputer")
            }

            MacCostTab(kind: .usage)
                .tabItem {
                    Label("Usage", systemImage: "chart.bar")
                }

            MacCostTab(kind: .routing)
                .tabItem {
                    Label("Routing", systemImage: "arrow.triangle.branch")
                }

            MacWorkspaceRulesSettingsTab()
                .tabItem {
                    Label("Rules", systemImage: "checkmark.shield")
                }
        }
        .frame(width: 520, height: 520)
    }
}

private struct MacWorkspaceRulesSettingsTab: View {
    @Environment(DaemonConnection.self) private var connection

    var body: some View {
        Form {
            if connection.teamWorkspaces.isEmpty {
                Section("Workspace Approval Rules") {
                    Text("No team workspaces configured on this Mac.")
                        .foregroundStyle(.secondary)
                }
            } else {
                ForEach(connection.teamWorkspaces) { ws in
                    Section(ws.name) {
                        if ws.rules.isEmpty {
                            Text("No approval rules yet.")
                                .foregroundStyle(.secondary)
                        } else {
                            ForEach(ws.rules) { rule in
                                HStack {
                                    VStack(alignment: .leading, spacing: 2) {
                                        Text(rule.patternLabel)
                                            .font(.system(.callout, design: .monospaced))
                                        Text("Added by \(rule.addedBy)")
                                            .font(.caption)
                                            .foregroundStyle(.secondary)
                                    }
                                    Spacer()
                                    Text(rule.level.label)
                                        .font(.caption.weight(.medium))
                                        .foregroundStyle(rule.level == .deny ? Theme.error : rule.level == .approver ? Theme.attention : .secondary)
                                }
                            }
                        }
                    }
                }
            }
        }
        .formStyle(.grouped)
        .onAppear {
            Task { await connection.refreshTeamState() }
        }
    }
}

/// Estimated spend or the routing rules for the machine in front.
private struct MacCostTab: View {
    enum Kind { case usage, routing }
    @Environment(Machines.self) private var machines
    let kind: Kind

    var body: some View {
        if machines.all.isEmpty {
            Text("No machines paired yet.").foregroundStyle(.secondary)
        } else {
            switch kind {
            case .usage: CostUsageContent(connection: machines.current).formStyle(.grouped)
            case .routing: RoutingContent(connection: machines.current).formStyle(.grouped)
            }
        }
    }
}
