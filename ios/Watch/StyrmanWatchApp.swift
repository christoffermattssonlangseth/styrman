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
