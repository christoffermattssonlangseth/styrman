import AppKit
import Foundation
import UserNotifications

/// Native macOS AppDelegate handling UNUserNotificationCenter with Allow / Deny actions.
@MainActor
final class MacAppDelegate: NSObject, NSApplicationDelegate, UNUserNotificationCenterDelegate {
    var machines: Machines?

    func applicationDidFinishLaunching(_ notification: Notification) {
        NSWindow.allowsAutomaticWindowTabbing = false
        Diagnostics.shared.start()
        let center = UNUserNotificationCenter.current()
        center.delegate = self

        let allow = UNNotificationAction(identifier: "ALLOW", title: "Allow once", options: [])
        let allowAlways = UNNotificationAction(identifier: "ALLOW", title: "Allow always", options: [])
        let deny = UNNotificationAction(identifier: "DENY", title: "Deny", options: [.destructive])
        let adminApprove = UNNotificationAction(identifier: "ADMIN_APPROVE", title: "Approve", options: [])
        let adminDeny = UNNotificationAction(identifier: "ADMIN_DENY", title: "Deny", options: [.destructive])

        center.setNotificationCategories([
            UNNotificationCategory(identifier: "PERMISSION_ACT", actions: [allow, deny], intentIdentifiers: [], options: []),
            UNNotificationCategory(identifier: "PERMISSION_ACT_ALWAYS", actions: [allowAlways, deny], intentIdentifiers: [], options: []),
            UNNotificationCategory(identifier: "PERMISSION", actions: [], intentIdentifiers: [], options: []),
            UNNotificationCategory(identifier: "ADMIN_ACT", actions: [adminApprove, adminDeny], intentIdentifiers: [], options: []),
            UNNotificationCategory(identifier: "ADMIN", actions: [adminApprove, adminDeny], intentIdentifiers: [], options: []),
            UNNotificationCategory(identifier: "JOB", actions: [], intentIdentifiers: [], options: []),
            UNNotificationCategory(identifier: "TURN", actions: [], intentIdentifiers: [], options: []),
            UNNotificationCategory(identifier: "TURN_FAILED", actions: [], intentIdentifiers: [], options: []),
            UNNotificationCategory(identifier: "QUESTION", actions: [], intentIdentifiers: [], options: []),
        ])
    }

    static func enableNotifications() async {
        #if DEBUG
        if ProcessInfo.processInfo.environment["STYR_NO_PUSH"] == "1" { return }
        #endif
        let center = UNUserNotificationCenter.current()
        let settings = await center.notificationSettings()
        if settings.authorizationStatus == .notDetermined {
            _ = try? await center.requestAuthorization(options: [.alert, .sound, .badge])
        }
    }

    nonisolated func userNotificationCenter(
        _ center: UNUserNotificationCenter,
        willPresent notification: UNNotification
    ) async -> UNNotificationPresentationOptions {
        [.banner, .list, .sound]
    }

    nonisolated func userNotificationCenter(
        _ center: UNUserNotificationCenter,
        didReceive response: UNNotificationResponse
    ) async {
        let content = response.notification.request.content
        let info = content.userInfo
        let session = info["session"] as? String
        let machine = info["machine"] as? String
        let action = response.actionIdentifier

        if action == "ALLOW" || action == "DENY",
           let session,
           let request = info["request"] as? String,
           let option = info[action == "ALLOW" ? "allow" : "deny"] as? String,
           let creds = await CredentialStore.machine(for: session, named: machine) {
            try? await QuickAnswer.answer(creds, session: session, request: request, option: option)
            return
        }

        if content.categoryIdentifier == "JOB",
           let job = Machines.RequestedJob(request: info["request"] as? String, machine: machine) {
            await MainActor.run {
                NSApp.activate(ignoringOtherApps: true)
                self.machines?.requestedJob = job
            }
            return
        }

        if let session {
            await MainActor.run {
                NSApp.activate(ignoringOtherApps: true)
                self.machines?.open(session: session, machine: machine)
            }
        }
    }
}
