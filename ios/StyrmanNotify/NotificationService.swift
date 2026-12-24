// When a notification arrives, ask the Mac (directly, over Tailscale) which session
// it's about and what it said: the subtitle becomes your latest message to that
// session, the body the command it wants to run (with Allow / Deny) or the first
// line of its reply. The push itself never carries any of that. If the Mac can't be
// reached in time, the notification stays as it was and tapping it opens the session.

import Foundation
import UserNotifications
import WidgetKit

final class NotificationService: UNNotificationServiceExtension, @unchecked Sendable {
    private var deliver: ((UNNotificationContent) -> Void)?
    private var original: UNNotificationContent?

    override func didReceive(_ request: UNNotificationRequest,
                             withContentHandler contentHandler: @escaping (UNNotificationContent) -> Void) {
        deliver = contentHandler
        original = request.content
        let info = request.content.userInfo
        let category = request.content.categoryIdentifier
        guard !CredentialStore.loadAll().machines.isEmpty,
              let mutable = request.content.mutableCopy() as? UNMutableNotificationContent else {
            contentHandler(request.content)
            return
        }
        // Team administration pushes carry a request ID (no session): fetch the change
        // from the Mac and attach Approve/Deny actions.
        if category == "ADMIN", let reqId = info["request"] as? String {
            let box = Box(service: self, content: mutable, unchanged: request.content)
            Task.detached {
                guard let (creds, adminReq) = await TeamAdminAPI.machine(forAdminRequest: reqId) else {
                    return box.finishAdmin(nil, machine: nil)
                }
                box.finishAdmin(adminReq, machine: creds.deviceId)
            }
            return
        }
        if category == "USAGE_DECISION", let id = info["request"] as? String {
            let box = Box(service: self, content: mutable, unchanged: request.content)
            Task.detached {
                guard let (creds, start) = await UsageStartAPI.machine(for: id) else {
                    return box.finishUsage(nil, machine: nil)
                }
                box.finishUsage(start, machine: creds.deviceId)
            }
            return
        }
        guard let session = info["session"] as? String else {
            contentHandler(request.content)
            return
        }
        // Only this extension touches these until it hands one back.
        let box = Box(service: self, content: mutable, unchanged: request.content)
        let req = category == "PERMISSION" ? info["request"] as? String : nil
        Task.detached {
            // Paired with several machines: the one that has this session.
            guard let creds = await CredentialStore.machine(for: session) else {
                return box.finish(with: nil, brief: nil, machine: nil)
            }
            async let refresh: Void = Self.refreshWidget(creds)
            async let brief = try? QuickAnswer.brief(creds, session: session)
            let details: QuickAnswer.Details?
            if let req {
                details = try? await QuickAnswer.details(creds, session: session, request: req)
            } else {
                details = nil
            }
            let b = await brief
            await refresh
            box.finish(with: details, brief: b, machine: creds.deviceId)
        }
    }

    private static func fetchSnapshot(_ credentials: Credentials) async throws -> WidgetSnapshot {
        let started = Date.now
        var request = URLRequest(url: credentials.httpBase.appending(path: "v1/live"))
        request.timeoutInterval = 8
        request.setValue("Bearer \(credentials.token)", forHTTPHeaderField: "Authorization")
        let (data, response) = try await URLSession.shared.data(for: request)
        guard (response as? HTTPURLResponse)?.statusCode == 200 else { throw URLError(.badServerResponse) }
        let live = try JSONDecoder().decode(LiveState.self, from: data)
        return WidgetSnapshot(state: live, updated: started, host: credentials.host)
    }

    private static func refreshWidget(_ credentials: Credentials) async {
        guard let snapshot = try? await fetchSnapshot(credentials),
              CredentialStore.load()?.token == credentials.token else { return }
        snapshot.save()
        WidgetCenter.shared.reloadTimelines(ofKind: "Agents")
    }

    /// Hands the notification and this service to the task (they're not Sendable).
    private final class Box: @unchecked Sendable {
        let service: NotificationService
        let content: UNMutableNotificationContent
        let unchanged: UNNotificationContent
        init(service: NotificationService, content: UNMutableNotificationContent, unchanged: UNNotificationContent) {
            self.service = service
            self.content = content
            self.unchanged = unchanged
        }

        func finishUsage(_ start: UsageStart?, machine: String?) {
            if let machine { content.userInfo["machine"] = machine }
            if let start, start.state == .asking {
                content.body = "\(start.title) · \(start.reason)"
                if let suggested = start.title(for: start.suggested) {
                    content.subtitle = "Suggested · \(suggested)"
                }
                content.categoryIdentifier = UsageDecisionCategories.add(start)
            }
            service.finish(content)
        }

        func finishAdmin(_ req: AdminRequest?, machine: String?) {
            var changed = false
            if let machine, CredentialStore.loadAll().machines.count > 1 {
                content.userInfo["machine"] = machine
                changed = true
            }
            if let req, req.status == .pending {
                content.subtitle = "Requested by \(req.requestedBy)"
                content.body = req.change.summary
                content.categoryIdentifier = "ADMIN_ACT"
                changed = true
            }
            service.finish(changed ? content : unchanged)
        }

        func finish(with d: QuickAnswer.Details?, brief b: QuickAnswer.Brief?, machine: String?) {
            var changed = false
            // Which machine it came from, for the app (opening it, answering from here).
            if let machine, CredentialStore.loadAll().machines.count > 1 {
                content.userInfo["machine"] = machine
                changed = true
            }
            if let b, unchanged.categoryIdentifier != "JOB" {
                content.title = "\(b.agent) · \(b.repo)"
                if let asked = b.asked { content.subtitle = "“\(asked)”" }
                changed = true
            }
            switch unchanged.categoryIdentifier {
            case "PERMISSION":
                // Allow once when the agent offers it; otherwise (e.g. agy's "Do you trust
                // this folder?") its only Allow, on a button that says it's for always.
                if let d, d.open, let allow = d.allowOnce ?? d.allowAlways, let deny = d.deny {
                    if b?.asked == nil { content.subtitle = "Needs your approval" }
                    let text = d.text.count > 400 ? String(d.text.prefix(399)) + "…" : d.text
                    content.body = b?.asked == nil ? text : "Needs approval: \(text)"
                    content.categoryIdentifier = d.allowOnce != nil ? "PERMISSION_ACT" : "PERMISSION_ACT_ALWAYS"
                    content.userInfo["allow"] = allow.id
                    content.userInfo["deny"] = deny.id
                    changed = true
                }
            case "TURN", "TURN_FAILED":
                // Still waiting for you: its reply's first line says what it finished,
                // and you can answer it from here.
                if let b, b.status == "waiting" {
                    if unchanged.categoryIdentifier == "TURN", let line = b.line {
                        let summary = unchanged.body.firstIndex(of: "\n").map {
                            String(unchanged.body[$0...])
                        } ?? ""
                        content.body = line + summary
                    }
                    if b.acceptsPrompts == true {
                        content.userInfo["original_category"] = unchanged.categoryIdentifier
                        content.categoryIdentifier = "TURN_REPLY"
                        // It ended with options: each a button (sent as your reply).
                        if let steps = b.nextSteps, !steps.isEmpty,
                           NotificationCard.stepsBelong(to: NotificationCard.turn(of: unchanged.userInfo["request"] as? String), brief: b) {
                            content.userInfo["steps"] = Array(steps.prefix(3))
                            #if targetEnvironment(macCatalyst)
                            content.categoryIdentifier = NextStepCategories.add(Array(steps.prefix(3)))
                            #endif
                        }
                        changed = true
                    }
                }
            default:
                break
            }
            service.finish(changed ? content : unchanged)
        }
    }

    override func serviceExtensionTimeWillExpire() {
        if let original { finish(original) }
    }

    fileprivate func finish(_ content: UNNotificationContent) {
        let d = deliver
        deliver = nil
        d?(content)
    }
}

/// A notification's actions are its category's, so options that differ each time
/// need a category of their own: registered here just before it's shown, alongside
/// the app's fixed ones, keeping only the last few.
enum NextStepCategories {
    static let prefix = "TURN_STEPS_"

    static func add(_ steps: [String]) -> String {
        let id = prefix + UUID().uuidString
        let center = UNUserNotificationCenter.current()
        let done = DispatchSemaphore(value: 0)
        center.getNotificationCategories { existing in
            let kept = existing.filter { !$0.identifier.hasPrefix(prefix) }
            let recent = existing.filter { $0.identifier.hasPrefix(prefix) }.suffix(7)
            let reply = UNTextInputNotificationAction(identifier: "REPLY", title: "Reply",
                                                      options: [.authenticationRequired],
                                                      icon: .init(systemImageName: "arrowshape.turn.up.left"),
                                                      textInputButtonTitle: "Send", textInputPlaceholder: "Message")
            let actions = steps.enumerated().map { i, step in
                UNNotificationAction(identifier: "STEP_\(i)", title: step, options: [.authenticationRequired],
                                     icon: .init(systemImageName: "arrow.turn.down.right"))
            } + [reply]
            let category = UNNotificationCategory(identifier: id, actions: actions, intentIdentifiers: [],
                                                  hiddenPreviewsBodyPlaceholder: "Finished", options: [])
            center.setNotificationCategories(kept.union(recent).union([category]))
            done.signal()
        }
        _ = done.wait(timeout: .now() + 2)
        return id
    }
}


enum UsageDecisionCategories {
    static func add(_ start: UsageStart) -> String {
        let prefix = "USAGE_DECISION_"
        let id = prefix + start.id
        let center = UNUserNotificationCenter.current()
        let done = DispatchSemaphore(value: 0)
        center.getNotificationCategories { existing in
            let kept = existing.filter { !$0.identifier.hasPrefix(prefix) }
            let recent = existing.filter { $0.identifier.hasPrefix(prefix) && $0.identifier != id }.suffix(15)
            let actions = [UsageStartChoice.wait, .substitute, .cancel].compactMap { choice in
                start.title(for: choice).map { title in
                    UNNotificationAction(identifier: "USAGE_\(choice.rawValue)", title: title,
                                         options: choice == .cancel ? [.authenticationRequired, .destructive] : [.authenticationRequired])
                }
            }
            let category = UNNotificationCategory(identifier: id, actions: actions, intentIdentifiers: [],
                                                  hiddenPreviewsBodyPlaceholder: "Usage decision", options: [])
            center.setNotificationCategories(kept.union(recent).union([category]))
            done.signal()
        }
        _ = done.wait(timeout: .now() + 2)
        return id
    }
}
