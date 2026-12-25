// "This looks wrong": shake the iPhone or choose it from a menu, and the screen, the
// items on it, the app's build and recent connection events go to the Mac, which can
// start a helper to fix it. The screenshot is taken before the sheet opens.

#if os(iOS)
import SwiftUI
import UIKit

/// The conversation items in view now. Not observed: rows report into it as they
/// scroll, and nothing redraws.
@MainActor
final class ScreenItems {
    static let shared = ScreenItems()
    private var rows: [UUID: (session: String, ids: [String])] = [:]
    /// The window each shown conversation is in, by its foreground id.
    private var windows: [UUID: WeakWindow] = [:]
    private struct WeakWindow { weak var window: UIWindow? }

    func place(_ conversation: UUID, in window: UIWindow?) {
        windows[conversation] = window.map { WeakWindow(window: $0) }
    }

    /// The conversations shown in `window`, in a steady order.
    func conversations(_ shown: [UUID: (session: String, machine: String?)],
                       in window: UIWindow) -> [(session: String, machine: String?)] {
        shown.filter { windows[$0.key]?.window === window }.map(\.value)
            .sorted { $0.session < $1.session }
    }

    func show(_ row: UUID, session: String, ids: [String]) { rows[row] = (session, ids) }
    func hide(_ row: UUID) { rows.removeValue(forKey: row) }
    func ids(in session: String) -> Set<String> {
        Set(rows.values.filter { $0.session == session }.flatMap(\.ids))
    }
}

/// What was on screen when the report was asked for.
struct LooksWrongCapture {
    var report: LooksWrongReport
    var screenshot: UIImage?
    /// The Mac the report goes to.
    var connection: DaemonConnection
}

@MainActor
final class LooksWrong {
    static let shared = LooksWrong()
    /// Set by the app (not in the demo).
    weak var machines: Machines?
    private weak var sheet: UIViewController?
    private var capturing = false
    /// Recent items sent along for context, in view or not.
    nonisolated static let recentItems = 20
    /// Views on screen that use the shake themselves (a card deck's undo).
    var shakeTakers = 0

    private init() {
        #if !targetEnvironment(macCatalyst)
        // A shake reports the screen. (While typing, iOS keeps the shake for undo.)
        NotificationCenter.default.addObserver(forName: .styrmanDeviceShaken, object: nil, queue: .main) { _ in
            MainActor.assumeIsolated {
                if LooksWrong.shared.shakeTakers == 0 { LooksWrong.shared.report() }
            }
        }
        #endif
    }

    /// Capture the screen and open the sheet. `afterMenu`: wait for the menu that
    /// was tapped to close, so it isn't in the picture.
    func report(afterMenu: Bool = false) {
        guard !capturing, sheet?.presentingViewController == nil,
              let machines, machines.paired else { return }
        capturing = true
        Task { @MainActor in
            defer { capturing = false }
            if afterMenu { try? await Task.sleep(for: .milliseconds(600)) }
            guard let window = Self.window() else { return }
            let capture = Self.capture(machines: machines, window: window)
            present(capture, machines: machines, in: window)
        }
    }

    private static func window() -> UIWindow? {
        let scenes = UIApplication.shared.connectedScenes.compactMap { $0 as? UIWindowScene }
            .filter { $0.activationState == .foregroundActive }
        let windows = scenes.flatMap(\.windows)
        // Each scene has a key window; the one in use also looks active.
        return windows.first { $0.isKeyWindow && $0.traitCollection.activeAppearance == .active }
            ?? windows.first(where: \.isKeyWindow) ?? windows.first
    }

    private static func picture(of window: UIWindow) -> UIImage {
        let format = UIGraphicsImageRendererFormat()
        format.scale = min(window.screen.scale, 2)
        return UIGraphicsImageRenderer(bounds: window.bounds, format: format).image { _ in
            window.drawHierarchy(in: window.bounds, afterScreenUpdates: false)
        }
    }

    private static func capture(machines: Machines, window: UIWindow) -> LooksWrongCapture {
        // Only what the pictured window shows, so picture and Mac belong together.
        let shown = ScreenItems.shared.conversations(machines.foregroundConversations, in: window)
        var connection = machines.current
        var sessions: [LooksWrongReport.Session] = []
        for (index, place) in shown.enumerated() {
            let owner = machines.all.first { $0.credentials?.deviceId == place.machine && place.machine != nil }
                ?? machines.connection(for: place.session)
            if index == 0 { connection = owner }
            guard !sessions.contains(where: { $0.session == place.session }),
                  let timeline = owner.existingTimeline(for: place.session) else { continue }
            sessions.append(.init(session: place.session, lastSeq: timeline.lastSeq,
                                  items: rows(timeline.items, onScreen: ScreenItems.shared.ids(in: place.session))))
        }
        let report = LooksWrongReport(app: build(), sessions: sessions, events: ConnectionLog.shared.events)
        return LooksWrongCapture(report: report, screenshot: picture(of: window), connection: connection)
    }

    /// The items in view, and the latest ones, oldest first.
    static func rows(_ items: [TimelineItem], onScreen: Set<String>) -> [LooksWrongReport.Row] {
        let recent = Set(items.suffix(recentItems).map(\.id))
        var found = Set<String>()
        var rows: [LooksWrongReport.Row] = []
        for item in items {
            // Tool rows report their calls, which also go by the event's number.
            var call: String?
            if case .tool(_, let tool) = item { call = tool.call }
            let visible = onScreen.contains(item.id) || call.map(onScreen.contains) == true
            guard visible || recent.contains(item.id) else { continue }
            found.insert(item.id)
            if let call { found.insert(call) }
            rows.append(.init(id: item.id, kind: item.kindName, onScreen: visible))
        }
        // Drawn under an id the items don't have (a reply still arriving).
        for id in onScreen.subtracting(found).sorted() {
            rows.append(.init(id: id, kind: "", onScreen: true))
        }
        return rows
    }

    private static func build() -> LooksWrongReport.App {
        let info = Bundle.main.infoDictionary
        let version = info?["CFBundleShortVersionString"] as? String ?? "?"
        let number = info?["CFBundleVersion"] as? String ?? "?"
        // The version number rarely changes; the program's own date tells builds apart.
        let built = Bundle.main.executableURL
            .flatMap { try? $0.resourceValues(forKeys: [.contentModificationDateKey]).contentModificationDate }
            .map { ISO8601DateFormatter().string(from: $0) } ?? ""
        #if targetEnvironment(macCatalyst)
        let platform = "Mac"
        #else
        let platform = UIDevice.current.model
        #endif
        return .init(version: "\(version) (\(number))", built: built, platform: platform,
                     system: ProcessInfo.processInfo.operatingSystemVersionString)
    }

    private func present(_ capture: LooksWrongCapture, machines: Machines, in window: UIWindow) {
        var top = window.rootViewController
        while let next = top?.presentedViewController, !next.isBeingDismissed { top = next }
        guard let top else { return }
        let host = UIHostingController(rootView: AnyView(EmptyView()))
        host.rootView = AnyView(LooksWrongView(capture: capture, machines: machines) { [weak host] in
            host?.dismiss(animated: true)
        }.tint(Theme.accent).appThemeAppearance())
        host.modalPresentationStyle = .formSheet
        sheet = host
        top.present(host, animated: true)
    }
}

extension TimelineItem {
    var kindName: String {
        switch self {
        case .divider: "divider"
        case .user: "user"
        case .assistant: "assistant"
        case .reasoning: "reasoning"
        case .tool: "tool"
        case .permission: "permission"
        case .plan: "plan"
        case .notice: "notice"
        case .file: "file"
        case .checks: "checks"
        case .goalReport: "goal_report"
        }
    }
}

extension DaemonConnection {
    func saveLooksWrong(_ report: LooksWrongReport) async throws -> String {
        let body = try JSONEncoder().encode(report)
        let (data, status) = try await httpCall("v1/looks-wrong", method: "POST", body: body, timeout: 60)
        guard status == 200 else { throw Self.looksWrongFailure(status, data) }
        return try JSONDecoder().decode(LooksWrongSaved.self, from: data).id
    }

    func looksWrongReports() async throws -> [LooksWrongList.Entry] {
        let (data, status) = try await httpCall("v1/looks-wrong", timeout: 15)
        guard status == 200 else { throw Self.looksWrongFailure(status, data) }
        return try JSONDecoder().decode(LooksWrongList.self, from: data).reports ?? []
    }

    func fixLooksWrong(_ id: String, shareScreenshot: Bool) async throws -> LooksWrongFix {
        // A new worktree and agent can take a while.
        let body = try JSONEncoder().encode(LooksWrongFixRequest(shareScreenshot: shareScreenshot))
        let (data, status) = try await httpCall("v1/looks-wrong/\(id)/fix", method: "POST", body: body, timeout: 110)
        guard status == 200 else { throw Self.looksWrongFailure(status, data) }
        return try JSONDecoder().decode(LooksWrongFix.self, from: data)
    }

    private static func looksWrongFailure(_ status: Int, _ data: Data) -> Error {
        let message = (try? JSONSerialization.jsonObject(with: data) as? [String: Any])?["error"] as? String
        if status == 404, message == nil {
            return QuickAnswer.Failure.status(status, "Update Styrman on the Mac to report screen problems.")
        }
        return QuickAnswer.Failure.status(status, message ?? "The Mac couldn't do that (\(status)).")
    }
}
#endif
