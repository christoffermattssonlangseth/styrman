import SwiftUI

@main
struct StyrmanApp: App {
    @UIApplicationDelegateAdaptor private var appDelegate: AppDelegate
    @State private var machines = Machines()
    @State private var pendingLink: PairingLink?
    @Environment(\.scenePhase) private var scenePhase

    private var connection: DaemonConnection { machines.current }

    var body: some Scene {
        WindowGroup {
            RootView(pendingLink: $pendingLink)
                .environment(machines)
                .environment(connection)
                .tint(Theme.accent)
                .onOpenURL { url in
                    // styrman://session/<id>: from the Live Activity or the widget.
                    if url.scheme == "styrman", url.host() == "session", let id = url.pathComponents.dropFirst().first {
                        machines.open(session: id)
                    } else if let link = PairingLink(url: url) {
                        pendingLink = link
                    }
                }
                .onChange(of: connection.sessions, initial: true) { _, sessions in
                    LiveActivities.shared.connection = connection
                    if connection.state == .connected {
                        LiveActivities.shared.update(sessions, host: connection.host)
                    }
                }
                .onChange(of: connection.state, initial: true) { _, state in
                    // Whether the Mac has natural voices (and wake them up).
                    Speaker.shared.connection = connection
                    if state == .connected { Task { await Speaker.shared.refreshMac() } }
                }
                .onChange(of: connection.sessionsLoaded) { _, loaded in
                    if loaded {
                        LiveActivities.shared.update(connection.sessions, host: connection.host)
                    }
                }
                .onChange(of: scenePhase, initial: true) { _, phase in
                    switch phase {
                    case .active:
                        appDelegate.machines = machines
                        machines.setActive(true)
                        if machines.paired { Task { await AppDelegate.enablePush() } }
                    case .background: machines.setActive(false)
                    default: break
                    }
                }
        }
    }
}

struct RootView: View {
    @Environment(Machines.self) private var machines
    @Binding var pendingLink: PairingLink?

    var body: some View {
        @Bindable var machines = machines
        Group {
            if !machines.paired {
                PairingView()
            } else {
                // A machine of its own: switching starts its list afresh.
                SessionListView()
                    .id(ObjectIdentifier(machines.current))
            }
        }
        .sheet(item: $pendingLink) { link in
            ConfirmPairingView(link: link)
        }
        .sheet(isPresented: $machines.adding) {
            PairingView(adding: true)
        }
        #if DEBUG
        // UI automation (simulator): STYR_AUTOPAIR=<styrman://pair link> pairs without the sheet.
        .task {
            if let s = ProcessInfo.processInfo.environment["STYR_AUTOPAIR"], let url = URL(string: s),
               let link = PairingLink(url: url), !machines.all.contains(where: { $0.credentials?.wsURL == link.wsURL }) {
                try? await machines.pair(with: link, deviceName: "Simulator")
            }
        }
        #endif
    }
}

extension PairingLink: Identifiable {
    var id: String { wsURL.absoluteString + code }
}
