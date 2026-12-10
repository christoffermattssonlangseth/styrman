import AppKit
import SwiftUI

@main
struct StyrmanMacApp: App {
    @NSApplicationDelegateAdaptor private var appDelegate: MacAppDelegate
    @State private var machines = Machines()
    @State private var appState = MacAppState()
    @State private var pendingLink: PairingLink?
    @AppStorage(ConversationStyle.key) private var conversationStyle = ConversationStyle.chat
    @Environment(\.openWindow) private var openWindow

    private var waitingSessions: [(DaemonConnection, SessionSummary, PermissionItem?)] {
        var out: [(DaemonConnection, SessionSummary, PermissionItem?)] = []
        for conn in machines.all where conn.state == .connected {
            for s in conn.sessions {
                if s.status == .needsApproval {
                    let perm = conn.timeline(for: s.id).openPermissions.last
                    out.append((conn, s, perm))
                } else if s.status == .waiting {
                    out.append((conn, s, nil))
                }
            }
        }
        return out
    }

    private var approvalCount: Int {
        waitingSessions.filter { $0.1.status == .needsApproval }.count
    }

    var body: some Scene {
        WindowGroup(id: "main") {
            MacRootView(pendingLink: $pendingLink)
                .environment(machines)
                .environment(machines.current)
                .environment(appState)
                .frame(minWidth: 820, minHeight: 540)
                .onAppear {
                    appDelegate.machines = machines
                    IdeasStore.shared.machines = machines
                    machines.setActive(true)
                    Task { await MacAppDelegate.enableNotifications() }
                }
                .onOpenURL { url in
                    if url.scheme == "styrman", url.host() == "session",
                       let id = url.pathComponents.dropFirst().first {
                        machines.open(session: id)
                    } else if let link = PairingLink(url: url) {
                        pendingLink = link
                    }
                }
        }
        .defaultSize(width: 1120, height: 740)
        .commands {
            let activeId = machines.activeSessionId
            let activeConn = activeId.map { machines.connection(for: $0) }
            let activeSummary = activeId.flatMap { activeConn?.session($0) }
            let activeTimeline = activeId.flatMap { activeConn?.timeline(for: $0) }
            let hasOpenApproval: Bool = {
                guard let activeSummary, let activeTimeline, let activeConn,
                      let perm = activeTimeline.openPermissions.last,
                      perm.options.contains(where: { $0.kind.isAllow }),
                      !activeConn.isApproverOnlyForCurrentUser(tool: perm.tool, cwd: activeSummary.cwd) else {
                    return false
                }
                return true
            }()
            let canStop = activeSummary.map {
                ($0.status == .working || $0.status == .needsApproval) && $0.hasLiveControls
            } ?? false
            let familyIds: [String] = {
                guard let activeId, let activeConn else { return [] }
                return MacHelpers.family(of: activeId, in: activeConn.sessions)
            }()

            CommandGroup(replacing: .newItem) {
                Button("New Session") { machines.perform(.newSession) }
                    .keyboardShortcut("n", modifiers: .command)
                    .disabled(!machines.paired)
            }

            CommandGroup(after: .sidebar) {
                Button("Inbox") { machines.perform(.showInbox) }
                    .keyboardShortcut("i", modifiers: .command)
                    .disabled(!machines.paired)
                Button("Jobs") { machines.perform(.showJobs) }
                Button("Usage") { machines.perform(.showUsage) }
                    .disabled(!machines.paired)
                Divider()
                Picker("Conversation style", selection: $conversationStyle) {
                    ForEach(ConversationStyle.allCases) { Text($0.rawValue).tag($0) }
                }
            }

            CommandMenu("Session") {
                Button("Next Session") { machines.perform(.step(1)) }
                    .keyboardShortcut(.downArrow, modifiers: .command)
                    .disabled(!machines.paired)
                Button("Previous Session") { machines.perform(.step(-1)) }
                    .keyboardShortcut(.upArrow, modifiers: .command)
                    .disabled(!machines.paired)
                Button("Refresh") { machines.perform(.refresh) }
                    .keyboardShortcut("r", modifiers: .command)
                    .disabled(!machines.paired)
                Divider()
                Button("Approve") { machines.perform(.approveOpen) }
                    .keyboardShortcut(.return, modifiers: .command)
                    .disabled(!hasOpenApproval)
                Button("Deny") { machines.perform(.denyOpen) }
                    .keyboardShortcut(.delete, modifiers: .command)
                    .disabled(!hasOpenApproval)
                Button("Stop") { machines.perform(.stopActive) }
                    .keyboardShortcut(".", modifiers: .command)
                    .disabled(!canStop)
                Divider()
                Button("Rename…") { machines.perform(.renameActive) }
                    .disabled(activeSummary == nil)
                Button(activeSummary?.status == .done ? "Remove" : "Stop Sharing") {
                    machines.perform(.stopSharingActive)
                }
                .disabled(activeSummary == nil)
            }

            CommandMenu("Go") {
                AgentNavigationCommands()
                Divider()
                if familyIds.count > 1, let activeConn {
                    ForEach(Array(familyIds.prefix(9).enumerated()), id: \.element) { i, id in
                        let label: String = {
                            guard let s = activeConn.session(id) else {
                                return i == 0 ? "Lead" : "Helper \(i)"
                            }
                            let name = s.name ?? s.repoName
                            return i == 0 ? "Lead: \(name)" : "\(s.agent.displayName): \(name)"
                        }()
                        Button(label) { machines.perform(.openFamily(i)) }
                            .keyboardShortcut(KeyEquivalent(Character("\(i + 1)")), modifiers: [.option, .command])
                    }
                    Divider()
                }
                ForEach(1...9, id: \.self) { n in
                    Button("Session \(n)") { machines.perform(.open(n)) }
                        .keyboardShortcut(KeyEquivalent(Character("\(n)")), modifiers: .command)
                        .disabled(!machines.paired)
                }
            }
        }

        Settings {
            MacSettingsView()
                .environment(machines)
                .environment(machines.current)
        }

        MenuBarExtra {
            MacMenuBarContent(
                waiting: waitingSessions,
                openApp: { sessionId in
                    NSApp.activate(ignoringOtherApps: true)
                    openWindow(id: "main")
                    if let sessionId {
                        appState.selection = .session(sessionId)
                    }
                }
            )
        } label: {
            HStack(spacing: 4) {
                Image(systemName: approvalCount > 0 ? "helm" : "helm")
                if !waitingSessions.isEmpty {
                    Text("\(waitingSessions.count)")
                        .monospacedDigit()
                }
            }
        }
        .menuBarExtraStyle(.window)
    }
}

struct MacRootView: View {
    @Environment(Machines.self) private var machines
    @Binding var pendingLink: PairingLink?

    var body: some View {
        @Bindable var machines = machines
        Group {
            if !machines.paired {
                MacPairingView(adding: false)
            } else {
                MacMainView()
            }
        }
        .sheet(item: $pendingLink) { link in
            MacConfirmPairingSheet(link: link)
        }
        .sheet(isPresented: $machines.adding) {
            MacPairingView(adding: true)
                .frame(width: 480, height: 420)
        }
    }
}

extension PairingLink: Identifiable {
    var id: String { wsURL.absoluteString + code }
}

/// MenuBarExtra popover listing open approvals with direct Allow/Deny and "Open Styrman".
struct MacMenuBarContent: View {
    let waiting: [(DaemonConnection, SessionSummary, PermissionItem?)]
    let openApp: (String?) -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack {
                Text("Styrman")
                    .font(.headline)
                Spacer()
                Text(waiting.isEmpty ? "All quiet" : "\(waiting.count) waiting")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }

            Divider()

            if waiting.isEmpty {
                Text("No agents waiting for approval or reply.")
                    .font(.callout)
                    .foregroundStyle(.secondary)
                    .padding(.vertical, 8)
            } else {
                ScrollView {
                    VStack(alignment: .leading, spacing: 8) {
                        ForEach(waiting, id: \.1.id) { conn, session, perm in
                            VStack(alignment: .leading, spacing: 6) {
                                Button {
                                    openApp(session.id)
                                } label: {
                                    HStack(spacing: 6) {
                                        AgentSquareAvatar(agent: session.agent, size: 18, radius: 4)
                                        Text(session.name ?? session.repoName)
                                            .font(.callout.weight(.medium))
                                            .lineLimit(1)
                                        Spacer()
                                        Text(Theme.label(for: session.status))
                                            .font(.caption2)
                                            .foregroundStyle(session.status == .needsApproval ? Theme.attention : .secondary)
                                    }
                                }
                                .buttonStyle(.plain)

                                if let perm {
                                    Text(MacHelpers.displayTitle(perm.tool, cwd: session.cwd))
                                        .font(.system(.caption, design: .monospaced))
                                        .lineLimit(2)
                                        .foregroundStyle(.secondary)
                                    if !conn.isApproverOnlyForCurrentUser(tool: perm.tool, cwd: session.cwd) {
                                        HStack(spacing: 6) {
                                            if let allow = perm.options.first(where: { $0.kind == .allowOnce }) ?? perm.options.first(where: { $0.kind.isAllow }) {
                                                Button("Allow") {
                                                    _ = conn.resolvePermission(session: session.id, request: perm.request, option: allow.id)
                                                }
                                                .buttonStyle(.borderedProminent)
                                                .controlSize(.small)
                                            }
                                            if let deny = perm.options.first(where: { $0.kind == .rejectOnce || $0.kind == .rejectAlways }) {
                                                Button("Deny", role: .destructive) {
                                                    _ = conn.resolvePermission(session: session.id, request: perm.request, option: deny.id)
                                                }
                                                .buttonStyle(.bordered)
                                                .controlSize(.small)
                                            }
                                            Spacer()
                                        }
                                    }
                                }
                            }
                            .padding(8)
                            .background(.quaternary.opacity(0.4), in: RoundedRectangle(cornerRadius: 8))
                        }
                    }
                }
                .frame(maxHeight: 280)
            }

            Divider()

            HStack {
                Button("Open Styrman") {
                    openApp(nil)
                }
                .buttonStyle(.borderedProminent)
                .controlSize(.small)
                Spacer()
                Button("Quit") {
                    NSApp.terminate(nil)
                }
                .buttonStyle(.borderless)
                .controlSize(.small)
                .foregroundStyle(.secondary)
            }
        }
        .padding(12)
        .frame(width: 300)
    }
}
