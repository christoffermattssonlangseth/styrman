// Push notifications: permission prompt, APNs registration, and opening the
// session a notification is about.

import SwiftUI
import UserNotifications

@MainActor
final class AppDelegate: NSObject, UIApplicationDelegate, UNUserNotificationCenterDelegate {
    /// Set by StyrmanApp so callbacks can reach the connection.
    var connection: DaemonConnection? {
        didSet { openPendingSession() }
    }
    /// A tapped notification's session, held until the connection exists: when a tap
    /// launches the app, iOS often delivers it before the scene is active.
    private var pendingSession: String?

    private func openPendingSession() {
        guard let connection, let id = pendingSession else { return }
        pendingSession = nil
        connection.requestedSession = id
    }

    func application(_ application: UIApplication,
                     didFinishLaunchingWithOptions launchOptions: [UIApplication.LaunchOptionsKey: Any]? = nil) -> Bool {
        Diagnostics.shared.start()
        let center = UNUserNotificationCenter.current()
        center.delegate = self
        // Approvals the extension could look up get Allow / Deny right on the notification.
        // Allowing needs the phone unlocked (Face ID); denying doesn't.
        let allow = UNNotificationAction(identifier: "ALLOW", title: "Allow once",
                                         options: [.authenticationRequired], icon: .init(systemImageName: "checkmark"))
        let deny = UNNotificationAction(identifier: "DENY", title: "Deny",
                                        options: [.destructive], icon: .init(systemImageName: "xmark"))
        // A finished turn the Mac could look up gets Reply: what you type goes to the
        // session like a message from the app. It can set the agent working, so it
        // needs the phone unlocked too.
        let reply = UNTextInputNotificationAction(identifier: "REPLY", title: "Reply",
                                                  options: [.authenticationRequired],
                                                  icon: .init(systemImageName: "arrowshape.turn.up.left"),
                                                  textInputButtonTitle: "Send", textInputPlaceholder: "Message")
        center.setNotificationCategories([
            UNNotificationCategory(identifier: "TURN_REPLY", actions: [reply], intentIdentifiers: [],
                                   hiddenPreviewsBodyPlaceholder: "Finished", options: []),
            UNNotificationCategory(identifier: "PERMISSION_ACT", actions: [allow, deny], intentIdentifiers: [],
                                   hiddenPreviewsBodyPlaceholder: "Needs your approval", options: []),
            UNNotificationCategory(identifier: "PERMISSION", actions: [], intentIdentifiers: [], options: []),
        ])
        return true
    }

    func application(_ application: UIApplication, didRegisterForRemoteNotificationsWithDeviceToken deviceToken: Data) {
        connection?.pushToken = deviceToken.map { String(format: "%02x", $0) }.joined()
    }

    func application(_ application: UIApplication, didFailToRegisterForRemoteNotificationsWithError error: Error) {
        connection?.lastError = "Notifications unavailable: \(error.localizedDescription)"
    }

    /// Ask once (after pairing), then register with APNs on every launch.
    static func enablePush() async {
        #if DEBUG
        // Screenshots (simulator): no permission prompt over the app.
        if ProcessInfo.processInfo.environment["STYR_NO_PUSH"] == "1" { return }
        #endif
        let center = UNUserNotificationCenter.current()
        let settings = await center.notificationSettings()
        var allowed = settings.authorizationStatus == .authorized
        if settings.authorizationStatus == .notDetermined {
            allowed = (try? await center.requestAuthorization(options: [.alert, .sound, .badge])) ?? false
        }
        if allowed { UIApplication.shared.registerForRemoteNotifications() }
    }

    // Foreground: styrd doesn't push to a connected app, but show anything that arrives.
    nonisolated func userNotificationCenter(_ center: UNUserNotificationCenter, willPresent notification: UNNotification)
        async -> UNNotificationPresentationOptions {
        [.banner, .list, .sound]
    }

    nonisolated func userNotificationCenter(_ center: UNUserNotificationCenter, didReceive response: UNNotificationResponse) async {
        let content = response.notification.request.content
        let info = content.userInfo
        let session = info["session"] as? String
        let action = response.actionIdentifier
        if action == "REPLY", let session,
           let text = (response as? UNTextInputNotificationResponse)?.userText
               .trimmingCharacters(in: .whitespacesAndNewlines), !text.isEmpty {
            do {
                guard let creds = CredentialStore.load() else { throw QuickAnswer.Failure.status(0, "This phone isn't paired.") }
                try await QuickAnswer.reply(creds, session: session, text: text)
            } catch {
                // Your words aren't lost: they're in the notice, to copy.
                let n = UNMutableNotificationContent()
                n.title = content.title
                n.body = "Couldn't send “\(text)”: \(error.localizedDescription) Tap to open the session."
                n.userInfo = ["session": session]
                n.threadIdentifier = content.threadIdentifier
                try? await center.add(UNNotificationRequest(identifier: "reply-failed-\(UUID().uuidString)",
                                                            content: n, trigger: nil))
            }
            return
        }
        if action == "ALLOW" || action == "DENY" {
            // Answered from the notification: send it to the Mac without opening the app.
            guard let session, let request = info["request"] as? String,
                  let option = info[action == "ALLOW" ? "allow" : "deny"] as? String,
                  let creds = CredentialStore.load() else { return }
            do {
                try await QuickAnswer.answer(creds, session: session, request: request, option: option)
            } catch {
                // Say so, and let a tap open the session to answer there.
                let n = UNMutableNotificationContent()
                n.title = content.title
                n.body = "Couldn't answer from here: \(error.localizedDescription) Tap to open the session."
                n.userInfo = ["session": session]
                n.threadIdentifier = content.threadIdentifier
                try? await center.add(UNNotificationRequest(identifier: "answer-failed-\(request)", content: n, trigger: nil))
            }
            return
        }
        guard let session else { return }
        await MainActor.run {
            self.pendingSession = session
            self.openPendingSession()
        }
    }
}
