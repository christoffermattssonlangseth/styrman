// Styrman on the Apple Watch: what needs you, and Allow / Deny from the wrist.
// Everything goes through the paired iPhone (see `WatchStore`).

import SwiftUI
import UserNotifications
import WatchKit

@main
struct StyrmanWatchApp: App {
    @WKApplicationDelegateAdaptor private var delegate: WatchDelegate
    @Environment(\.scenePhase) private var phase

    var body: some Scene {
        WindowGroup {
            NeedsYouList()
                .onChange(of: phase) { _, now in
                    if now == .active { Task { await WatchStore.shared.refresh() } }
                }
        }
    }
}

final class WatchDelegate: NSObject, WKApplicationDelegate, UNUserNotificationCenterDelegate {
    func applicationDidFinishLaunching() {
        WatchStore.shared.start()
        let center = UNUserNotificationCenter.current()
        center.delegate = self
        // The phone's approval categories, with the same action ids. On the watch they
        // open the app, which sends the answer through the phone and shows what happened.
        let allow = UNNotificationAction(identifier: "ALLOW", title: "Allow once",
                                         options: [.authenticationRequired, .foreground])
        let allowAlways = UNNotificationAction(identifier: "ALLOW", title: "Allow always",
                                               options: [.authenticationRequired, .foreground])
        let deny = UNNotificationAction(identifier: "DENY", title: "Deny", options: [.destructive, .foreground])
        center.setNotificationCategories([
            UNNotificationCategory(identifier: "PERMISSION_ACT", actions: [allow, deny], intentIdentifiers: [], options: []),
            UNNotificationCategory(identifier: "PERMISSION_ACT_ALWAYS", actions: [allowAlways, deny],
                                   intentIdentifiers: [], options: []),
        ])
        Self.scheduleRefresh()
    }

    /// The face's count goes stale while the app is closed: ask the phone now and then.
    static func scheduleRefresh() {
        WKApplication.shared().scheduleBackgroundRefresh(withPreferredDate: .now.addingTimeInterval(15 * 60),
                                                         userInfo: nil) { _ in }
    }

    func handle(_ backgroundTasks: Set<WKRefreshBackgroundTask>) {
        for task in backgroundTasks {
            switch task {
            case let refresh as WKApplicationRefreshBackgroundTask:
                // Out of reach, this queues one ask; the list then comes back as context.
                Task { @MainActor in
                    await WatchStore.shared.refresh()
                    Self.scheduleRefresh()
                    refresh.setTaskCompletedWithSnapshot(false)
                }
            case let delivery as WKWatchConnectivityRefreshBackgroundTask:
                // The list arrives through the session's delegate; give it a moment.
                Task { @MainActor in
                    try? await Task.sleep(nanoseconds: 3_000_000_000)
                    delivery.setTaskCompletedWithSnapshot(false)
                }
            default:
                task.setTaskCompletedWithSnapshot(false)
            }
        }
    }

    nonisolated func userNotificationCenter(_ center: UNUserNotificationCenter, willPresent notification: UNNotification)
        async -> UNNotificationPresentationOptions {
        await WatchStore.shared.refresh()
        return [.banner, .list, .sound]
    }

    nonisolated func userNotificationCenter(_ center: UNUserNotificationCenter, didReceive response: UNNotificationResponse) async {
        let content = response.notification.request.content
        let info = content.userInfo
        let action = response.actionIdentifier
        let answer: WatchStore.NotificationAnswer?
        if action == "ALLOW" || action == "DENY",
           let session = info["session"] as? String, let request = info["request"] as? String,
           let option = info[action == "ALLOW" ? "allow" : "deny"] as? String {
            answer = .init(machine: info["machine"] as? String ?? "", session: session, request: request,
                           option: option, allow: action == "ALLOW", title: content.title)
        } else {
            answer = nil
        }
        await MainActor.run {
            if let answer { WatchStore.shared.notificationAnswer = answer }
        }
        await WatchStore.shared.refresh()
    }
}
