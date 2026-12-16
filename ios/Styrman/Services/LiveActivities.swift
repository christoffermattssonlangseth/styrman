// Runs the Live Activity while the app is open, and hands styrd the tokens it needs
// to keep it current (and start one) while the app is closed. Also keeps the
// home-screen widget's snapshot fresh.

#if !targetEnvironment(macCatalyst)
import ActivityKit
#endif
import Foundation
import SwiftUI
import WidgetKit

/// Keep activity and widget updates scoped to the current connection's list batch.
struct LiveActivityUpdates: View {
    let connection: DaemonConnection

    var body: some View {
        Color.clear
            .onChange(of: connection.sessions, initial: true) { _, sessions in
                LiveActivities.shared.connection = connection
                if connection.state == .connected {
                    LiveActivities.shared.update(sessions, host: connection.host)
                }
            }
            .onChange(of: connection.sessionsLoaded) { _, loaded in
                if loaded {
                    LiveActivities.shared.update(connection.sessions, host: connection.host)
                }
            }
    }
}

@MainActor
final class LiveActivities {
    static let shared = LiveActivities()
    weak var connection: DaemonConnection?
    private var observing = Set<String>()
    private var lastWidget: LiveState?
    /// While off: the Mac's tokens were taken back this launch.
    private var withdrawn = false

    var enabled: Bool {
        // Off unless you switch it on (Settings): it showed little you can't see in
        // the app or a notification. Switched off once where it was on before.
        get {
            let d = UserDefaults.standard
            if !d.bool(forKey: "liveActivityOffByDefault") {
                d.set(true, forKey: "liveActivityOffByDefault")
                d.set(false, forKey: "liveActivity")
            }
            return d.object(forKey: "liveActivity") as? Bool ?? false
        }
        set {
            UserDefaults.standard.set(newValue, forKey: "liveActivity")
            if newValue {
                // The Mac may start one again while the app is closed.
                if let startToken { register(kind: "start", startToken) }
            } else {
                // Off means off: end what shows, and take back both tokens, or the
                // Mac would keep updating it, or start a new one.
                Task { await endAll() }
                register(kind: "start", nil)
            }
        }
    }

    /// The push-to-start token, kept to hand back when switched on again (iOS
    /// gives it only when it changes).
    private var startToken: Data?

    private init() {
        #if !targetEnvironment(macCatalyst)
        // Push-to-start: lets styrd start the activity while the app is closed.
        Task { [weak self] in
            for await data in Activity<StyrmanActivityAttributes>.pushToStartTokenUpdates {
                guard let self else { return }
                self.startToken = data
                if self.enabled { self.register(kind: "start", data) }
            }
        }
        // Activities started by a push get their own update token.
        Task { [weak self] in
            for await activity in Activity<StyrmanActivityAttributes>.activityUpdates {
                guard let self else { return }
                if self.enabled {
                    self.observe(activity)
                } else {
                    // Started by the Mac before it heard this was off.
                    nonisolated(unsafe) let activity = activity
                    Task { await activity.end(nil, dismissalPolicy: .immediate) }
                }
            }
        }
        #endif
    }

    /// A finished agent waiting this long for your next message leaves the activity
    /// (as the Mac has it, `STALE_TURN`); approvals and questions stay.
    static let staleTurn: TimeInterval = 60 * 60

    static func state(of sessions: [SessionSummary], now: Date = .now) -> LiveState {
        let staleBefore = (now.timeIntervalSince1970 - staleTurn) * 1000
        let live = sessions
            // A helper that answered waits for its agent, not you (as the Mac counts).
            .filter { $0.shared && $0.status != .done && $0.status != .unknown && !$0.isResting }
            .filter { !($0.status == .waiting && Double($0.updatedMs) < staleBefore) }
            .sorted { a, b in
                a.status.needsUser != b.status.needsUser ? a.status.needsUser : a.updatedMs > b.updatedMs
            }
        let rows = live
            .filter { $0.status.needsUser || $0.status == .working }
            .prefix(3)
            .map { s in
                let status: String = switch s.status {
                case .needsApproval: "needs_approval"
                case .waiting: "waiting"
                case .error: "error"
                default: "working"
                }
                return LiveRow(agent: s.agent.displayName, repo: s.repoName, status: status, session: s.id,
                               since: Date(timeIntervalSince1970: Double(s.updatedMs) / 1000), line: Self.line(of: s))
            }
        return LiveState(working: live.filter { $0.status == .working }.count,
                         needs: live.filter { $0.status.needsUser }.count,
                         rows: Array(rows))
    }

    /// "Run `cargo test`" → "cargo test" for an approval; paths relative to the folder.
    private static func line(of s: SessionSummary) -> String? {
        guard var a = s.activity?.trimmingCharacters(in: .whitespacesAndNewlines), !a.isEmpty else { return nil }
        if let cwd = s.cwd, !cwd.isEmpty { a = a.replacingOccurrences(of: cwd.hasSuffix("/") ? cwd : cwd + "/", with: "") }
        if s.status == .needsApproval, let o = a.firstIndex(of: "`"), let c = a[a.index(after: o)...].firstIndex(of: "`") {
            a = String(a[a.index(after: o)..<c])
        }
        return String(a.prefix(90))
    }

    /// Called whenever the session list changes (app in the foreground).
    func update(_ sessions: [SessionSummary], host: String) {
        let state = Self.state(of: sessions)
        if state != lastWidget || (WidgetSnapshot.load()?.staleAt ?? .distantPast) <= .now {
            lastWidget = state
            WidgetSnapshot(state: state, updated: .now, host: host).save()
            WidgetCenter.shared.reloadAllTimelines()
        }
        #if !targetEnvironment(macCatalyst)
        guard enabled else {
            // Off: end any still showing, and take back the Mac's token to start
            // one (once per launch, when the Mac is reachable).
            if !Activity<StyrmanActivityAttributes>.activities.isEmpty {
                Task { await Self.endEverything() }
            }
            if !withdrawn, connection != nil {
                withdrawn = true
                register(kind: "start", nil)
                register(kind: "update", nil)
            }
            return
        }
        guard ActivityAuthorizationInfo().areActivitiesEnabled else { return }
        #if DEBUG
        // Screenshots (simulator): starting one asks for notifications over the app.
        if ProcessInfo.processInfo.environment["STYR_NO_PUSH"] == "1" { return }
        #endif
        // ActivityKit's handles are safe to use from here; Swift can't tell.
        nonisolated(unsafe) let current = Activity<StyrmanActivityAttributes>.activities
        if state.isIdle {
            if !current.isEmpty { Task { await Self.endEverything() } }
            register(kind: "update", nil)
        } else if let a = current.first {
            nonisolated(unsafe) let a = a
            Task { await a.update(ActivityContent(state: state, staleDate: nil)) }
            observe(a)
        } else if let a = try? Activity.request(attributes: StyrmanActivityAttributes(),
                                                 content: ActivityContent(state: state, staleDate: nil),
                                                 pushType: .token) {
            observe(a)
        }
        #endif
    }

    private func endAll() async {
        await Self.endEverything()
        register(kind: "update", nil)
    }

    nonisolated private static func endEverything() async {
        #if !targetEnvironment(macCatalyst)
        for a in Activity<StyrmanActivityAttributes>.activities {
            await a.end(nil, dismissalPolicy: .immediate)
        }
        #endif
    }

    #if !targetEnvironment(macCatalyst)
    private func observe(_ activity: Activity<StyrmanActivityAttributes>) {
        guard !observing.contains(activity.id) else { return }
        observing.insert(activity.id)
        Task { [weak self] in
            for await data in activity.pushTokenUpdates where self?.enabled == true {
                self?.register(kind: "update", data)
            }
        }
    }
    #endif

    private func register(kind: String, _ data: Data?) {
        connection?.registerActivityToken(kind: kind, token: data.map { $0.map { String(format: "%02x", $0) }.joined() })
    }
}
