import SwiftUI
import UserNotifications

@main
struct StyrmanApp: App {
    @UIApplicationDelegateAdaptor private var appDelegate: AppDelegate
    /// Built on first use: not at all on the safe screen.
    @State private var lazyMachines = LazyMachines()
    private let safeMode = SafeMode.shared
    @State private var pendingLink: PairingLink?
    @State private var demo: Machines?
    @State private var showPairing = false
    #if !targetEnvironment(macCatalyst)
    @State private var grace = GraceHolder()
    #endif
    @Environment(\.scenePhase) private var scenePhase
    #if targetEnvironment(macCatalyst)
    @Environment(\.openWindow) private var openWindow
    @AppStorage(ConversationStyle.key) private var conversationStyle = ConversationStyle.defaultValue
    #endif

    private var machines: Machines { lazyMachines.value }
    private var connection: DaemonConnection { machines.current }

    var body: some Scene {
        WindowGroup {
            #if targetEnvironment(macCatalyst)
            if safeMode.active {
                safeRoot
            } else {
                liveRoot.appThemeAppearance()
            }
            #else
            // Nothing of the theme around the safe screen: it may be what crashes.
            if safeMode.active {
                safeRoot
            } else {
                Group {
                    if let demo {
                        DemoSessionList(onPair: leaveDemo)
                            .environment(demo)
                            .environment(demo.current)
                    } else {
                        liveRoot
                    }
                }
                .tint(Theme.accent)
                .appThemeAppearance()
                #if DEBUG
                .task {
                    if ProcessInfo.processInfo.environment["STYR_DEMO"] == "1", demo == nil {
                        enterDemo()
                    }
                }
                #endif
            }
            #endif
        }
        #if targetEnvironment(macCatalyst)
        .commands {
            // The safe screen builds nothing of the full app, menus included.
            let machines = safeMode.active ? lazyMachines.unused : lazyMachines.value
            let activeId = machines.activeSessionId
            let activeConnection = activeId.map { machines.connection(for: $0) }
            let activeSummary = activeId.flatMap { activeConnection?.session($0) }
            let activeTimeline = activeId.flatMap { activeConnection?.timeline(for: $0) }
            let hasOpenApproval: Bool = {
                guard let activeSummary, let activeTimeline, let activeConnection else { return false }
                guard let perm = activeTimeline.openPermissions.last,
                      !perm.isQuestion, !perm.isTerminalWait,
                      !activeConnection.isApproverOnlyForCurrentUser(tool: perm.tool, cwd: activeSummary.cwd) else {
                    return false
                }
                return true
            }()
            let canStop = activeSummary.map {
                ($0.status == .working || $0.status == .needsApproval) && $0.hasLiveControls
            } ?? false
            let familyIds: [String] = {
                guard let activeId, let activeConnection else { return [] }
                return SessionDetailView.family(of: activeId, in: activeConnection.sessions)
            }()

            CommandGroup(replacing: .appSettings) {
                Button("Settings…") { openWindow(id: "settings") }
                    .keyboardShortcut(",")
            }
            CommandGroup(replacing: .newItem) {
                Button("New Session") { machines.perform(.newSession) }
                    .keyboardShortcut("n")
                    .disabled(!machines.paired)
            }
            CommandGroup(replacing: .sidebar) {
                Button("Toggle Sidebar") { machines.perform(.toggleSidebar) }
                    .keyboardShortcut("s", modifiers: [.control, .command])
                    .disabled(!machines.paired)
            }
            CommandGroup(after: .sidebar) {
                Button("Open Terminal") { machines.perform(.openTerminal) }
                    .keyboardShortcut("t")
                    .disabled(!machines.paired)
                Button("Toggle Terminal") { machines.perform(.toggleTerminal) }
                    .keyboardShortcut("`", modifiers: .control)
                    .disabled(!machines.paired)
                Divider()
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
            WorkloadMachineCommands(machines: machines)
            CommandMenu("Session") {
                // ⌘↓/⌘↑ walk the list, as in Mail and Messages.
                Button("Next Session") { machines.perform(.step(1)) }
                    .keyboardShortcut(.downArrow, modifiers: .command)
                    .disabled(!machines.paired)
                Button("Previous Session") { machines.perform(.step(-1)) }
                    .keyboardShortcut(.upArrow, modifiers: .command)
                    .disabled(!machines.paired)
                Button("Refresh") { machines.retryAll() }
                    .keyboardShortcut("r")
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
                Button("Stop All Agents") { machines.requestStopAll() }
                    .keyboardShortcut(".", modifiers: [.option, .command])
                    .disabled(machines.stoppableCount == 0)
                Divider()
                Button("Rename…") { machines.perform(.renameActive) }
                    .disabled(activeSummary == nil)
                Button(activeSummary?.status == .done ? "Remove" : "Stop Sharing") {
                    machines.perform(.stopSharingActive)
                }
                .disabled(activeSummary == nil)
            }
            CommandGroup(after: .help) {
                Button("This Looks Wrong") { LooksWrong.shared.report(afterMenu: true) }
                    .disabled(!machines.paired)
            }
            CommandMenu("Go") {
                AgentNavigationCommands()
                Divider()
                if familyIds.count > 1, let activeConnection {
                    ForEach(Array(familyIds.prefix(9).enumerated()), id: \.element) { i, id in
                        let label: String = {
                            guard let s = activeConnection.session(id) else {
                                return i == 0 ? "Lead" : "Helper \(i)"
                            }
                            let name = s.name ?? s.repoName
                            return i == 0 ? "Lead: \(name)" : "\(s.agent.displayName): \(name)"
                        }()
                        Button(label) { machines.perform(.openFamily(i)) }
                            .keyboardShortcut(KeyEquivalent(Character("\(i + 1)")), modifiers: [.command, .option])
                    }
                    Divider()
                }
                ForEach(1...9, id: \.self) { n in
                    Button("Session \(n)") { machines.perform(.open(n)) }
                        .keyboardShortcut(KeyEquivalent(Character("\(n)")))
                        .disabled(!machines.paired)
                }
            }
        }
        #endif
        #if targetEnvironment(macCatalyst)
        WindowGroup("Settings", id: "settings") {
            if safeMode.active {
                Text("Settings are part of the full app.")
            } else {
                SettingsView()
                    .waitingPresentation()
                    .environment(machines)
                    .environment(connection)
                    .tint(Theme.accent)
                    .appThemeAppearance()
            }
        }
        .defaultSize(width: 560, height: 640)
        #endif
    }
    private func enterDemo() {
        machines.setActive(false)
        LiveActivities.shared.connection = nil
        LooksWrong.shared.machines = nil
        Speaker.shared.connection = nil
        appDelegate.machines = nil
        IdeasStore.shared.machines = nil
        demo = DemoConnection.machines()
    }

    private func leaveDemo() {
        showPairing = true
        demo = nil
    }

    private var safeRoot: some View {
        SafeScreen(onTryFullApp: {
            lazyMachines.existing?.setActive(true)
            safeMode.tryFullApp()
        })
        // Opened over the running app (Home Screen action): stop its connections.
        .onAppear { lazyMachines.existing?.setActive(false) }
    }

    private var liveRoot: some View {
        RootView(pendingLink: $pendingLink, showPairing: $showPairing)
            .environment(\.startDemo, enterDemo)
            .environment(machines)
            .environment(connection)
            .tint(Theme.accent)
            .onOpenURL { url in
                // styrman://session/<id>: from the Live Activity or the widget.
                if url.scheme == "styrman", url.host() == "session", let id = url.pathComponents.dropFirst().first {
                    machines.open(session: id)
                } else if url.scheme == "styrman", let result = AppLink.parse(url) {
                    // styrman://form/… and styrman://new?…: a prefilled screen, never a start.
                    // Unpaired: no Mac to open it on, so pair first; the link is dropped.
                    if machines.paired { machines.requestedAppLink = .init(result: result) } else { showPairing = true }
                } else if let link = PairingLink(url: url) {
                    pendingLink = link
                }
            }
            .background { WaitingBadge(machines: machines) }
            .background { InboxWalkHost(machines: machines) }
            .background { LiveActivityUpdates(connection: connection) }
            .onChange(of: connection.state, initial: true) { _, state in
                // Whether the Mac has natural voices (and wake them up).
                Speaker.shared.connection = connection
                if state == .connected { Task { await Speaker.shared.refreshMac() } }
            }
            .onChange(of: scenePhase, initial: true) { _, phase in
                switch phase {
                case .active:
                    appDelegate.machines = machines
                    IdeasStore.shared.machines = machines
                    LooksWrong.shared.machines = machines
                    #if targetEnvironment(macCatalyst)
                    machines.setActive(true)
                    #else
                    grace.get(for: machines).becameActive()
                    #endif
                    machines.appResumed()
                    if let leftAt = AwayTracker.consumeIfAway() {
                        machines.requestDigest(sinceMs: leftAt)
                    }
                    if machines.paired { Task { await AppDelegate.enablePush() } }
                case .background:
                    AwayTracker.recordLeft()
                    #if targetEnvironment(macCatalyst)
                    machines.setActive(false)
                    #else
                    machines.appEnteredBackground()
                    // A short trip to another app keeps the connection (no reconnect).
                    grace.get(for: machines).enteredBackground()
                    #endif
                default: break
                }
            }
    }
}

/// The app's `Machines`, made when first asked for.
@MainActor
final class LazyMachines {
    private(set) var existing: Machines?
    var value: Machines {
        if let existing { return existing }
        let machines = Machines()
        existing = machines
        return machines
    }
    #if targetEnvironment(macCatalyst)
    /// Stands in for the menus on the safe screen: no machines, so it connects to nothing.
    private(set) lazy var unused = Machines(offline: [])
    #endif
}

struct RootView: View {
    @Environment(Machines.self) private var machines
    @Binding var pendingLink: PairingLink?
    @Binding var showPairing: Bool

    var body: some View {
        @Bindable var machines = machines
        Group {
            if showPairing || !machines.paired {
                PairingView(onBack: machines.paired ? { showPairing = false } : nil)
            } else {
                SessionLayoutView()
                    .modifier(StopAllPresentation(machines: machines))
                    // Links from other apps (both the classic list and the Workbench).
                    .modifier(AppLinkPresenter())
            }
        }
        .onChange(of: machines.all.map(\.credentials?.deviceId)) {
            if machines.paired { showPairing = false }
        }
        .waitingSheet(item: $pendingLink) { link in
            ConfirmPairingView(link: link)
        }
        .waitingSheet(isPresented: $machines.adding) {
            PairingView(adding: true)
        }
        #if DEBUG
        // UI automation (simulator): STYR_AUTOPAIR=<styrman://pair link> pairs without the sheet.
        .task {
            if let s = ProcessInfo.processInfo.environment["STYR_AUTOPAIR"], let url = URL(string: s),
               let link = PairingLink(url: url), !machines.all.contains(where: { $0.credentials?.wsURL == link.wsURL }) {
                try? await machines.pair(with: link, deviceName: Pairing.deviceName)
            }
        }
        #endif
    }
}

private struct StopAllPresentation: ViewModifier {
    let machines: Machines

    private struct Feedback {
        let id = UUID()
        let message: String
    }

    @State private var feedback: Feedback?

    func body(content: Content) -> some View {
        let targets = machines.stopAllConfirmation
        let count = targets?.count ?? 0
        let showing = Binding(
            get: { machines.stopAllConfirmation != nil },
            set: { if !$0 { machines.dismissStopAll() } }
        )
        content
            .confirmationDialog(count == 0 ? "No agents are working" : count == 1 ? "Stop 1 agent?" : "Stop \(count) agents?",
                                isPresented: showing, titleVisibility: .visible, presenting: targets) { targets in
                if !targets.isEmpty {
                Button("Stop all", role: .destructive) {
                    let stopped = machines.stopAll(confirmed: targets)
                    machines.dismissStopAll()
                    let message = switch stopped {
                    case 0: "No agents to stop"
                    case 1: "Stop requested for 1 agent"
                    default: "Stop requested for \(stopped) agents"
                    }
                    feedback = Feedback(message: message)
                }
                }
                Button(targets.isEmpty ? "OK" : "Cancel", role: .cancel) { machines.dismissStopAll() }
            } message: { targets in
                let names = targets.prefix(5).map(\.name).joined(separator: "\n")
                let remaining = targets.count - 5
                Text(targets.isEmpty ? "Nothing to stop right now." : remaining > 0 ? "\(names)\n…and \(remaining) more" : names)
            }
            .overlay(alignment: .top) {
                if let feedback {
                    Text(feedback.message)
                        .font(.footnote).padding(.horizontal, 12).padding(.vertical, 8)
                        .floatingSurface(.thinMaterial, in: Capsule())
                        .padding(.top, 8)
                        .allowsHitTesting(false)
                        .task(id: feedback.id) {
                            do { try await Task.sleep(for: .seconds(3)) } catch { return }
                            if self.feedback?.id == feedback.id { self.feedback = nil }
                        }
                }
            }
    }
}

extension PairingLink: Identifiable {
    var id: String { wsURL.absoluteString + code }
}

extension EnvironmentValues {
    @Entry var startDemo: (() -> Void)? = nil
    @Entry var pairFromDemo: (() -> Void)? = nil
}

struct DemoSessionList: View {
    let onPair: () -> Void

    var body: some View {
        SessionLayoutView()
            .modifier(DemoBanner())
            .environment(\.pairFromDemo, onPair)
    }
}

/// Also applied to the standard sheets, where the parent banner is covered.
struct DemoBanner: ViewModifier {
    @Environment(\.pairFromDemo) private var pair

    private var hidden: Bool {
        #if DEBUG
        // Screenshots (simulator): STYR_NO_BANNER=1 hides the demo banner.
        return ProcessInfo.processInfo.environment["STYR_NO_BANNER"] == "1"
        #else
        return false
        #endif
    }

    func body(content: Content) -> some View {
        if let pair, !hidden {
            content.safeAreaInset(edge: .top, spacing: 0) {
                HStack {
                    Label("Demo", systemImage: "play.circle.fill")
                        .font(.subheadline.weight(.semibold))
                    Text("Demo Mac")
                        .font(.subheadline)
                        .foregroundStyle(.secondary)
                    Spacer()
                    Button("Pair your Mac", action: pair)
                        .font(.subheadline.weight(.semibold))
                }
                .padding(.horizontal, 16)
                .padding(.vertical, 8)
                .background(.regularMaterial)
            }
        } else {
            content
        }
    }
}

#if !targetEnvironment(macCatalyst)
import UIKit

/// Builds the `BackgroundGrace` for the app's machines (once).
@MainActor
final class GraceHolder {
    private var value: BackgroundGrace?

    func get(for machines: Machines) -> BackgroundGrace {
        if let value { return value }
        let g = BackgroundGrace(
            beginTask: { expired in
                let id = UIApplication.shared.beginBackgroundTask(withName: "styrman-grace") {
                    MainActor.assumeIsolated { expired() }
                }
                return id.rawValue
            },
            endTask: { UIApplication.shared.endBackgroundTask(UIBackgroundTaskIdentifier(rawValue: $0)) },
            disconnect: { [weak machines] in machines?.setActive(false) },
            reconnect: { [weak machines] in machines?.setActive(true) })
        value = g
        return g
    }
}
#endif
