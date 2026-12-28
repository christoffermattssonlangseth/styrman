// Push notifications: permission prompt, APNs registration, and opening the
// session a notification is about.

import SwiftUI
import UserNotifications

@MainActor
final class AppDelegate: UIResponder, UIApplicationDelegate, UNUserNotificationCenterDelegate {
    #if targetEnvironment(macCatalyst)
    /// ⌘V is Styrman's own: a focused text box takes any paste, even of an image it
    /// then drops, so an image never got past it to the message box's attachments.
    /// Images (or image files copied in Finder) attach; anything else is pasted as usual.
    override func buildMenu(with builder: UIMenuBuilder) {
        super.buildMenu(with: builder)
        guard builder.system == .main else { return }
        func swap(_ elements: [UIMenuElement]) -> [UIMenuElement] {
            elements.map { element in
                if let menu = element as? UIMenu {
                    return menu.replacingChildren(swap(menu.children))
                }
                guard let command = element as? UICommand,
                      command.action == #selector(UIResponderStandardEditActions.paste(_:)) else { return element }
                return UIKeyCommand(title: command.title, image: command.image,
                                    action: #selector(styrmanPaste(_:)), input: "v", modifierFlags: .command)
            }
        }
        builder.replaceChildren(ofMenu: .standardEdit) { swap($0) }
    }

    @objc func styrmanPaste(_ sender: Any?) {
        if MacImagePaste.paste() { return }
        UIApplication.shared.sendAction(#selector(UIResponderStandardEditActions.paste(_:)), to: nil, from: sender, for: nil)
    }
    #endif
    /// Set by StyrmanApp so callbacks can reach the machines.
    var machines: Machines? {
        didSet {
            openPendingSession()
            openPendingDeck()
            openPendingTask()
            openPendingJob()
            if pendingInbox, let machines {
                pendingInbox = false
                machines.requestedInbox = true
            }
        }
    }
    /// A round-up was tapped before the machines existed (the tap launched the app).
    private var pendingInbox = false
    /// A tapped notification's session (and machine, when known), held until the
    /// machines exist: when a tap launches the app, iOS often delivers it before the
    /// scene is active.
    private var pendingSession: (id: String, machine: String?)?
    private var pendingJob: Machines.RequestedJob?
    private var pendingDeck: (id: String, machine: String?)?
    private var pendingTask: Machines.RequestedTask?

    private func openPendingSession() {
        guard let machines, let p = pendingSession else { return }
        pendingSession = nil
        machines.open(session: p.id, machine: p.machine)
    }

    private func openPendingJob() {
        guard let machines, let pendingJob else { return }
        machines.requestedJob = pendingJob
        self.pendingJob = nil
    }

    private func openPendingDeck() {
        guard let machines, let d = pendingDeck else { return }
        pendingDeck = nil
        machines.open(deck: d.id, machine: d.machine)
    }

    private func openPendingTask() {
        guard let machines, let pendingTask else { return }
        self.pendingTask = nil
        machines.requestedTask = pendingTask
    }

    #if !targetEnvironment(macCatalyst)
    /// The "Approvals only" Home Screen action (see `SafeMode`).
    func application(_ application: UIApplication, configurationForConnecting connectingSceneSession: UISceneSession,
                     options: UIScene.ConnectionOptions) -> UISceneConfiguration {
        if options.shortcutItem?.type == SafeMode.shortcutType { SafeMode.shared.open() }
        let configuration = UISceneConfiguration(name: nil, sessionRole: connectingSceneSession.role)
        configuration.delegateClass = SafeSceneDelegate.self
        return configuration
    }
    #endif

    func application(_ application: UIApplication,
                     didFinishLaunchingWithOptions launchOptions: [UIApplication.LaunchOptionsKey: Any]? = nil) -> Bool {
        Diagnostics.shared.start()
        #if DEBUG
        HangWatch.startIfAsked()
        #endif
        #if !targetEnvironment(macCatalyst)
        // The Apple Watch app asks through here, also when its message wakes the app.
        WatchRelay.shared.start()
        #endif
        let center = UNUserNotificationCenter.current()
        center.delegate = self
        // Approvals the extension could look up get Allow / Deny right on the notification.
        // Allowing needs the phone unlocked (Face ID); denying doesn't.
        let allow = UNNotificationAction(identifier: "ALLOW", title: "Allow once",
                                         options: [.authenticationRequired], icon: .init(systemImageName: "checkmark"))
        let allowAlways = UNNotificationAction(identifier: "ALLOW", title: "Allow always",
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
        let adminApprove = UNNotificationAction(identifier: "ADMIN_APPROVE", title: "Approve",
                                                options: [.authenticationRequired], icon: .init(systemImageName: "checkmark"))
        let adminDeny = UNNotificationAction(identifier: "ADMIN_DENY", title: "Deny",
                                             options: [.destructive], icon: .init(systemImageName: "xmark"))
        // Both open the app: the task screen needs the connection, and a claim is made
        // once the Mac holding the task is connected (see TaskNotificationRouting).
        let taskOpen = UNNotificationAction(identifier: "TASK_OPEN", title: "Open",
                                            options: [.foreground], icon: .init(systemImageName: "arrow.up.forward.app"))
        let taskClaim = UNNotificationAction(identifier: "TASK_CLAIM", title: "Claim",
                                             options: [.foreground, .authenticationRequired],
                                             icon: .init(systemImageName: "hand.raised"))
        // Both open the app on Workload and then act there, so the run is still
        // checked by the Mac (it refuses a stop for a run that isn't flagged).
        let stuckStop = UNNotificationAction(identifier: "STUCK_STOP", title: "Stop it",
                                             options: [.foreground, .authenticationRequired, .destructive],
                                             icon: .init(systemImageName: "stop.circle"))
        let stuckKeep = UNNotificationAction(identifier: "STUCK_KEEP", title: "Keep waiting",
                                             options: [.foreground], icon: .init(systemImageName: "clock"))
        center.setNotificationCategories([
            UNNotificationCategory(identifier: "STUCK_RUN", actions: [stuckStop, stuckKeep], intentIdentifiers: [],
                                   hiddenPreviewsBodyPlaceholder: "A run looks stuck", options: []),
            UNNotificationCategory(identifier: "TURN_REPLY", actions: [reply], intentIdentifiers: [],
                                   hiddenPreviewsBodyPlaceholder: "Finished", options: []),
            UNNotificationCategory(identifier: "PERMISSION_ACT", actions: [allow, deny], intentIdentifiers: [],
                                   hiddenPreviewsBodyPlaceholder: "Needs your approval", options: []),
            UNNotificationCategory(identifier: "PERMISSION_ACT_ALWAYS", actions: [allowAlways, deny], intentIdentifiers: [],
                                   hiddenPreviewsBodyPlaceholder: "Needs your approval", options: []),
            UNNotificationCategory(identifier: "PERMISSION", actions: [], intentIdentifiers: [], options: []),
            UNNotificationCategory(identifier: "ADMIN_ACT", actions: [adminApprove, adminDeny], intentIdentifiers: [],
                                   hiddenPreviewsBodyPlaceholder: "Team administration request", options: []),
            UNNotificationCategory(identifier: "ADMIN", actions: [adminApprove, adminDeny], intentIdentifiers: [],
                                   hiddenPreviewsBodyPlaceholder: "Team administration request", options: []),
            UNNotificationCategory(identifier: "TURN", actions: [], intentIdentifiers: [],
                                   hiddenPreviewsBodyPlaceholder: "Finished", options: []),
            UNNotificationCategory(identifier: "TURN_FAILED", actions: [], intentIdentifiers: [],
                                   hiddenPreviewsBodyPlaceholder: "Stopped with an error", options: []),
            UNNotificationCategory(identifier: "QUESTION", actions: [], intentIdentifiers: [],
                                   hiddenPreviewsBodyPlaceholder: "Asks a question", options: []),
            UNNotificationCategory(identifier: "SHARED", actions: [], intentIdentifiers: [], options: []),
            UNNotificationCategory(identifier: "DECK", actions: [], intentIdentifiers: [],
                                   hiddenPreviewsBodyPlaceholder: "Cards to review", options: []),
            UNNotificationCategory(identifier: "TASK", actions: [taskOpen, taskClaim], intentIdentifiers: [],
                                   hiddenPreviewsBodyPlaceholder: "Task for you", options: []),
            UNNotificationCategory(identifier: "TASK_DUE", actions: [taskOpen, taskClaim], intentIdentifiers: [],
                                   hiddenPreviewsBodyPlaceholder: "Task due", options: []),
            UNNotificationCategory(identifier: "HANDOFF", actions: [], intentIdentifiers: [],
                                   hiddenPreviewsBodyPlaceholder: "Handed you an item", options: []),
            UNNotificationCategory(identifier: "JOB", actions: [], intentIdentifiers: [],
                                   hiddenPreviewsBodyPlaceholder: "Job finished", options: []),
            UNNotificationCategory(identifier: "BRIEF", actions: [], intentIdentifiers: [],
                                   hiddenPreviewsBodyPlaceholder: "Morning brief", options: []),
            UNNotificationCategory(identifier: "ROUNDUP", actions: [], intentIdentifiers: [],
                                   hiddenPreviewsBodyPlaceholder: "Round-up", options: []),
        ])
        return true
    }

    func application(_ application: UIApplication, didRegisterForRemoteNotificationsWithDeviceToken deviceToken: Data) {
        machines?.pushToken = deviceToken.map { String(format: "%02x", $0) }.joined()
    }

    func application(_ application: UIApplication, didFailToRegisterForRemoteNotificationsWithError error: Error) {
        machines?.current.lastError = "Notifications unavailable: \(error.localizedDescription)"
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

    nonisolated static func suppressForegroundNotification(
        category: String, originalCategory: String?, isShowingSession: Bool
    ) -> Bool {
        let finished = originalCategory.map { $0 == "TURN" }
            ?? (category == "TURN" || category == "TURN_REPLY" || category.hasPrefix("TURN_STEPS_"))
        return (finished || category == "CHECKS") && isShowingSession
    }

    nonisolated func userNotificationCenter(_ center: UNUserNotificationCenter, willPresent notification: UNNotification)
        async -> UNNotificationPresentationOptions {
        let content = notification.request.content
        let category = content.categoryIdentifier
        let session = content.userInfo["session"] as? String
        let machine = content.userInfo["machine"] as? String
        let originalCategory = content.userInfo["original_category"] as? String
        let isShowingSession = await MainActor.run {
            session.map { machines?.showsForegroundConversation($0, machine: machine) == true } ?? false
        }
        return Self.suppressForegroundNotification(
            category: category, originalCategory: originalCategory, isShowingSession: isShowingSession
        ) ? [] : [.banner, .list, .sound]
    }

    // The completion-handler form, called back on the main thread: with the async
    // form iOS finishes the tap from a background thread, and UIKit stops the app
    // (an assertion in its state-restoration snapshot).
    nonisolated func userNotificationCenter(_ center: UNUserNotificationCenter, didReceive response: UNNotificationResponse,
                                            withCompletionHandler completionHandler: @escaping @Sendable () -> Void) {
        let tap = TappedNotification(response: response, center: center)
        Task { @MainActor in
            await self.handle(tap.response, center: tap.center)
            completionHandler()
        }
    }

    private nonisolated func handle(_ response: UNNotificationResponse, center: UNUserNotificationCenter) async {
        let content = response.notification.request.content
        let info = content.userInfo
        let session = info["session"] as? String
        let machine = info["machine"] as? String
        let action = response.actionIdentifier
        if content.categoryIdentifier.hasPrefix("USAGE_") {
            if action.hasPrefix("USAGE_"),
               let choice = UsageStartChoice(rawValue: String(action.dropFirst(6))),
               let id = info["request"] as? String {
                do {
                    guard let (creds, _) = await UsageStartAPI.machine(for: id, named: machine) else {
                        throw URLError(.resourceUnavailable)
                    }
                    _ = try await UsageStartAPI.request(creds, id: id, choice: choice)
                    return
                } catch {
                    let failure = UNMutableNotificationContent()
                    failure.title = content.title
                    failure.body = "Couldn't save usage decision. \(error.localizedDescription)"
                    failure.categoryIdentifier = "USAGE_RESULT"
                    failure.userInfo = info
                    try? await center.add(UNNotificationRequest(identifier: "usage-failed-\(id)", content: failure, trigger: nil))
                    return
                }
            }
            let destination: String?
            if let machine {
                destination = machine
            } else if let id = info["request"] as? String {
                destination = await UsageStartAPI.machine(for: id)?.0.deviceId
            } else {
                destination = nil
            }
            await MainActor.run {
                if let machines = self.machines {
                    if let destination, let conn = machines.all.first(where: { $0.credentials?.deviceId == destination }) {
                        machines.select(conn)
                    }
                    machines.requestedUsage = true
                }
            }
            return
        }
        if ["STUCK_RUN", "MACHINE"].contains(content.categoryIdentifier) {
            // Sessionless or not, it is about the Mac's workload.
            let run = info["request"] as? String
            await self.openStuckRun(machine: machine, run: run,
                                    choice: action == "STUCK_STOP" ? .stop : action == "STUCK_KEEP" ? .keep : nil)
            return
        }
        // Reply, or one of the options its answer ended with (see NextStepCategories).
        let typed = action == "REPLY" ? (response as? UNTextInputNotificationResponse)?.userText : nil
        let picked = action.hasPrefix("STEP_")
            ? Int(action.dropFirst(5)).flatMap { i in (info["steps"] as? [String]).flatMap { $0.indices.contains(i) ? $0[i] : nil } }
            : nil
        if let session,
           let text = (typed ?? picked)?.trimmingCharacters(in: .whitespacesAndNewlines), !text.isEmpty {
            do {
                guard let creds = await CredentialStore.machine(for: session, named: machine) else {
                    throw QuickAnswer.Failure.status(0, "None of the paired machines has this session.")
                }
                try await QuickAnswer.reply(creds, session: session, text: text,
                                            turn: picked == nil ? nil : NotificationCard.turn(of: info["request"] as? String))
            } catch {
                // Your words aren't lost: they're in the notice, to copy.
                let n = UNMutableNotificationContent()
                n.title = content.title
                n.body = "Couldn't send “\(text)”: \(error.localizedDescription) Tap to open the session."
                n.userInfo = ["session": session, "machine": machine ?? ""]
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
                  let creds = await CredentialStore.machine(for: session, named: machine) else { return }
            do {
                try await QuickAnswer.answer(creds, session: session, request: request, option: option)
            } catch {
                // Say so, and let a tap open the session to answer there.
                let n = UNMutableNotificationContent()
                n.title = content.title
                n.body = "Couldn't answer from here: \(error.localizedDescription) Tap to open the session."
                n.userInfo = ["session": session, "machine": machine ?? ""]
                n.threadIdentifier = content.threadIdentifier
                try? await center.add(UNNotificationRequest(identifier: "answer-failed-\(request)", content: n, trigger: nil))
            }
            #if !targetEnvironment(macCatalyst)
            // Also answered from a watch showing the phone's buttons: its list follows.
            await MainActor.run { WatchRelay.shared.refreshWatch() }
            #endif
            return
        }
        if action == "ADMIN_APPROVE" || action == "ADMIN_DENY" {
            guard let requestId = info["request"] as? String else { return }
            let decision: AdminDecision = action == "ADMIN_APPROVE" ? .approve : .deny
            do {
                let creds: Credentials
                if let machine, let c = CredentialStore.loadAll().machines.first(where: { $0.deviceId == machine }) {
                    creds = c
                } else if let found = await TeamAdminAPI.machine(forAdminRequest: requestId) {
                    creds = found.0
                } else {
                    throw TeamAPIError(status: 404, serverMessage: "Could not find this pending admin request on any paired Mac.")
                }
                _ = try await TeamAdminAPI.decide(creds, id: requestId, decision: decision)
            } catch {
                let n = UNMutableNotificationContent()
                n.title = content.title
                n.body = "Couldn't complete admin decision: \(error.localizedDescription) Tap to open Inbox."
                n.userInfo = ["request": requestId, "machine": machine ?? ""]
                n.categoryIdentifier = "ADMIN"
                try? await center.add(UNNotificationRequest(identifier: "admin-failed-\(requestId)", content: n, trigger: nil))
            }
            return
        }
        if content.categoryIdentifier == "JOB",
           let job = Machines.RequestedJob(request: info["request"] as? String, machine: machine) {
            await MainActor.run {
                self.pendingJob = job
                self.openPendingJob()
            }
            return
        }
        if content.categoryIdentifier == "BRIEF" {
            await MainActor.run {
                self.machines?.requestedMorningBrief = true
            }
            return
        }
        if content.categoryIdentifier == "ROUNDUP" {
            await MainActor.run {
                if let machines = self.machines { machines.requestedInbox = true } else { self.pendingInbox = true }
            }
            return
        }
        if content.categoryIdentifier == "HANDOFF" {
            await MainActor.run {
                self.machines?.requestedInbox = true
            }
            return
        }
        if (content.categoryIdentifier == "ADMIN" || content.categoryIdentifier == "ADMIN_ACT"),
           info["request"] is String {
            await MainActor.run {
                self.machines?.requestedInbox = true
            }
            return
        }
        if let task = Machines.RequestedTask(category: content.categoryIdentifier, payload: info, action: action) {
            await MainActor.run {
                self.pendingTask = task
                self.openPendingTask()
            }
            return
        }
        // The daemon sends the deck's id as `request` (the push carries no other field).
        if content.categoryIdentifier == "DECK" || info["deck"] is String,
           let deckId = (info["deck"] as? String) ?? (info["request"] as? String), !deckId.isEmpty {
            await MainActor.run {
                self.pendingDeck = (deckId, machine?.isEmpty == false ? machine : nil)
                self.openPendingDeck()
            }
            return
        }
        guard let session else { return }
        await MainActor.run {
            self.pendingSession = (session, machine?.isEmpty == false ? machine : nil)
            self.openPendingSession()
        }
    }
}

extension AppDelegate {
    enum StuckChoice { case stop, keep }

    /// Open Workload on the machine a stuck-run push came from, and act on the run
    /// once connected: **Stop it** or **Keep waiting** (a plain tap only opens).
    @MainActor
    func openStuckRun(machine: String?, run: String?, choice: StuckChoice?) async {
        guard let machines else { return }
        let named = machine.flatMap { $0.isEmpty ? nil : $0 }
        guard let connection = machines.all.first(where: {
            named == nil ? ($0.workloadSupported && $0.credentials != nil) : $0.credentials?.deviceId == named
        }), let id = connection.credentials?.deviceId else { return }
        machines.perform(.showWorkload(id))
        guard let run, let choice else { return }
        for _ in 0..<40 where !(connection.state == .connected && connection.workload.isOpen) {
            try? await Task.sleep(for: .milliseconds(250))
        }
        guard connection.state == .connected, connection.workload.isOpen else { return }
        connection.sendWorkloadAction(choice == .stop ? .workloadStop(id: run) : .workloadKeepWaiting(id: run))
    }
}

/// A tapped notification handed to the task that answers it (UIKit doesn't mark
/// the response Sendable; it's only read).
private struct TappedNotification: @unchecked Sendable {
    let response: UNNotificationResponse
    let center: UNUserNotificationCenter
}
