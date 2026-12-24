import UserNotifications
import SwiftUI

// A read-only handoff to the existing session review UI.
struct WaitingRequest: Identifiable {
    let connection: DaemonConnection
    let session: SessionSummary
    let permission: PermissionItem?

    var since: Date { permission?.requestedAt ?? session.updated }
    var title: String {
        if let permission, permission.tool.name == "AskUserQuestion",
           case .array(let questions)? = permission.tool.input["questions"],
           let question = questions.first?["question"]?.string {
            return question
        }
        return permission?.tool.title ?? session.activity ?? "Approval requested"
    }
    var id: String { identity }
    var identity: String { "\(ObjectIdentifier(connection)):\(session.id):\(permission?.request ?? "")" }

    static func reminderDue(since: Date, now: Date, minutes: Int) -> Bool {
        now.timeIntervalSince(since) >= Double(minutes * 60)
    }

    /// The oldest request outside the session on screen (that one shows its own card).
    static func oldestVisible(_ requests: [WaitingRequest], showingSession: String?) -> WaitingRequest? {
        requests.first { $0.session.id != showingSession }
    }

    /// The real deadline the daemon sent; never guessed from age.
    var expiresAt: Date? { permission?.expiresAt }

    /// A request that closes within this many seconds is offered ahead of an older one.
    static let urgentWithin: TimeInterval = 60

    /// The identity of the candidate with the earliest deadline still ahead and under
    /// `within` seconds away; nil when none (a missing deadline never counts).
    static func urgentIdentity(_ candidates: [(identity: String, expiresAt: Date?)], now: Date,
                               within: TimeInterval = urgentWithin) -> String? {
        candidates
            .compactMap { c in c.expiresAt.map { (c.identity, $0) } }
            .filter { $0.1 > now && $0.1.timeIntervalSince(now) < within }
            .min { $0.1 < $1.1 }?.0
    }

    /// A newer request (not `first`, outside the session on screen) about to expire.
    /// The Inbox order and the oldest-first pick are unchanged.
    static func urgent(_ requests: [WaitingRequest], showingSession: String?, first: WaitingRequest?,
                       now: Date) -> WaitingRequest? {
        let visible = requests.filter { $0.session.id != showingSession && $0.identity != first?.identity }
        guard let id = urgentIdentity(visible.map { ($0.identity, $0.expiresAt) }, now: now) else { return nil }
        return visible.first { $0.identity == id }
    }

    static func urgentLabel(expiresAt: Date, now: Date) -> String {
        "Review first · \(max(0, Int(expiresAt.timeIntervalSince(now).rounded(.up))))s left"
    }

    static func elapsed(since: Date, now: Date) -> String {
        let seconds = max(0, Int(now.timeIntervalSince(since)))
        if seconds < 60 { return "\(seconds) sec" }
        if seconds < 3600 { return "\(seconds / 60) min" }
        return "\(seconds / 3600) hr"
    }

    @MainActor static func all(in machines: Machines) -> [WaitingRequest] {
        machines.all.filter { $0.state == .connected }.flatMap { connection in
            connection.approvalSessions.flatMap { session in
                // Only a loaded timeline: views call this in their body, where creating one
                // (and loading its history) is a side effect. Waiting sessions are preloaded.
                let permissions = connection.existingTimeline(for: session.id)?.openPermissions ?? []
                return permissions.isEmpty
                    ? [WaitingRequest(connection: connection, session: session, permission: nil)]
                    : permissions.map { WaitingRequest(connection: connection, session: session, permission: $0) }
            }
        }.sorted {
            if $0.since != $1.since { return $0.since < $1.since }
            return $0.session.id < $1.session.id
        }
    }

    @MainActor static func count(in machines: Machines) -> Int {
        machines.all.filter { $0.state == .connected }.reduce(0) { count, connection in
            count + connection.approvalSessions.reduce(0) { subtotal, session in
                subtotal + max(1, connection.existingTimeline(for: session.id)?.openPermissions.count ?? 0)
            }
        }
    }
}

struct WaitingBar: View {
    @Environment(Machines.self) private var machines
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @AppStorage("approvalReminderMinutes") private var reminderMinutes = 3
    @State private var highlighted = false
    var showingSession: String? = nil
    let review: (WaitingRequest) -> Void
    var open: ((WaitingRequest) -> Void)? = nil
    let inbox: () -> Void

    var body: some View {
        let requests = WaitingRequest.all(in: machines)
        let first = WaitingRequest.oldestVisible(requests, showingSession: showingSession)
        let others = requests.count(where: { $0.session.id != showingSession }) - 1
        VStack(spacing: 0) {
            if let first {
                TimelineView(.periodic(from: .now, by: 15)) { context in
                  VStack(spacing: 0) {
                    HStack(spacing: 8) {
                        AgentSquareAvatar(agent: first.session.agent, size: 24, radius: 6)
                        VStack(alignment: .leading, spacing: 2) {
                            Text("\(first.session.agent.displayName) · \(first.session.name ?? first.session.title ?? first.session.repoName)")
                                .font(.caption.weight(.semibold))
                                .lineLimit(1)
                            HStack(spacing: 4) {
                                Text(first.title)
                                    .lineLimit(1)
                                Text(WaitingRequest.elapsed(since: first.since, now: context.date))
                                    .monospacedDigit()
                                    .fixedSize()
                            }
                            .font(.caption2)
                            .foregroundStyle(.secondary)
                        }
                        Spacer(minLength: 0)
                        Button { review(first) } label: {
                            Text("Review")
                                .font(.callout.weight(.semibold))
                                .foregroundStyle(Theme.onSolid)
                                .padding(.horizontal, 12)
                                .frame(minHeight: 34)
                                .background(Theme.solid, in: Capsule())
                        }
                        .buttonStyle(.plain)
                        .accessibilityLabel("Review waiting request in session")
                        if let open {
                            Button("Open") { open(first) }
                                .font(.caption)
                                .accessibilityLabel("Open waiting session")
                        }
                        if others > 0 {
                            Button("+\(others) more", action: inbox)
                                .font(.caption)
                                .accessibilityLabel("\(others) more waiting requests, open Inbox")
                        }
                    }
                    .padding(8)
                    .reportsShown(first.permission?.request, session: first.session.id, on: first.connection)
                    .background(Theme.surface)
                    .overlay(alignment: .top) {
                        Rectangle().fill(Theme.attention.opacity(highlighted ? 1 : 0.25))
                            .frame(height: highlighted ? 3 : 1)
                            .allowsHitTesting(false)
                    }
                    .task(id: WaitingRequest.reminderDue(since: first.since, now: context.date, minutes: reminderMinutes)) {
                        guard WaitingRequest.reminderDue(since: first.since, now: context.date, minutes: reminderMinutes),
                              machines.markWaitingReminderPulsed(first.identity), !reduceMotion else { return }
                        withAnimation(.easeInOut(duration: 0.3)) { highlighted = true }
                        try? await Task.sleep(for: .milliseconds(700))
                        withAnimation(.easeInOut(duration: 0.3)) { highlighted = false }
                    }
                    if let urgent = WaitingRequest.urgent(requests, showingSession: showingSession, first: first,
                                                          now: context.date) {
                        UrgentReviewRow(request: urgent, review: review)
                    }
                  }
                }
                .id(first.identity)
                .transition(.opacity)
            }
        }
        .animation(reduceMotion ? nil : .easeInOut(duration: 0.2), value: first?.identity)
    }
}

/// Tells the Mac a request is on screen, in an app that's in front: without that
/// it sends the push it spared a connected device (the app may have stalled).
private struct ReportsShown: ViewModifier {
    let request: String?
    let session: String
    let connection: DaemonConnection
    #if os(macOS)
    @Environment(\.controlActiveState) private var activeState
    private var inFront: Bool { activeState != .inactive }
    #else
    @Environment(\.scenePhase) private var scenePhase
    private var inFront: Bool { scenePhase == .active }
    #endif
    @State private var visible = false

    private struct Key: Equatable {
        let request: String?
        let inFront: Bool
        let supported: Bool
    }

    func body(content: Content) -> some View {
        content
            .onAppear {
                visible = true
                report()
            }
            .onDisappear { visible = false }
            .onChange(of: Key(request: request, inFront: inFront, supported: connection.requestShownSupported)) {
                if visible { report() }
            }
    }

    private func report() {
        guard inFront, let request else { return }
        connection.reportShown(session: session, request: request)
    }
}

/// "Review first · 42s left": a newer request that expires before the oldest one is reached.
/// Its own view so the countdown ticks each second without redrawing the bar.
private struct UrgentReviewRow: View {
    let request: WaitingRequest
    let review: (WaitingRequest) -> Void

    var body: some View {
        if let expiresAt = request.expiresAt {
            TimelineView(.periodic(from: .now, by: 1)) { context in
                let label = WaitingRequest.urgentLabel(expiresAt: expiresAt, now: context.date)
                // Past its deadline the row is gone, not a tappable "0s left".
                if context.date < expiresAt {
                Button { review(request) } label: {
                    HStack(spacing: 6) {
                        Image(systemName: "timer")
                        Text(label).monospacedDigit()
                        Text("· \(request.session.name ?? request.session.title ?? request.session.repoName)")
                            .foregroundStyle(.secondary)
                            .lineLimit(1)
                        Spacer(minLength: 0)
                    }
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(Theme.attention)
                    .padding(.horizontal, 8)
                    .frame(minHeight: 32)
                    .background(Theme.surface)
                }
                .buttonStyle(.plain)
                .accessibilityLabel("\(label), \(request.session.agent.displayName) \(request.session.name ?? request.session.repoName)")
                }
            }
        }
    }
}

extension View {
    /// Report `request` (nil: nothing open here) as displayed while this view is on screen.
    func reportsShown(_ request: String?, session: String, on connection: DaemonConnection) -> some View {
        modifier(ReportsShown(request: request, session: session, connection: connection))
    }

    @ViewBuilder
    private func waitingSheetRoot(enabled: Bool) -> some View {
        if enabled {
            #if os(macOS)
            modifier(NativeWaitingSheet())
            #else
            waitingPresentation(presented: true)
            #endif
        } else {
            self
        }
    }

    func waitingSheet<Content: View>(isPresented: Binding<Bool>, onDismiss: (() -> Void)? = nil,
                                    waitingBar: Bool = true, @ViewBuilder content: @escaping () -> Content) -> some View {
        modifier(WaitingSheetPresented(isPresented: isPresented, onDismiss: onDismiss) {
            content().waitingSheetRoot(enabled: waitingBar)
        })
    }

    func waitingSheet<Item: Identifiable, Content: View>(item: Binding<Item?>, onDismiss: (() -> Void)? = nil,
                                                         @ViewBuilder content: @escaping (Item) -> Content) -> some View {
        modifier(WaitingSheetItem(item: item, onDismiss: onDismiss) { item in
            content(item).waitingSheetRoot(enabled: true)
        })
    }

    /// Hand `Machines` to a presented view explicitly. Mac Catalyst sheets built while the
    /// app reconnects (on activation, from a notification) crashed with "No Observable
    /// object of type Machines found": the presentation lost the inherited environment.
    @ViewBuilder
    func carrying(_ machines: Machines?) -> some View {
        if let machines { environment(machines) } else { self }
    }
}

/// `waitingSheet(isPresented:)`: reads `Machines` where the sheet is attached and passes it on.
private struct WaitingSheetPresented<Sheet: View>: ViewModifier {
    @Environment(Machines.self) private var machines: Machines?
    @Environment(\.textSizing) private var textSizing
    @Binding var isPresented: Bool
    let onDismiss: (() -> Void)?
    @ViewBuilder let sheet: () -> Sheet

    func body(content: Content) -> some View {
        content.sheet(isPresented: $isPresented, onDismiss: onDismiss) {
            sheet().carrying(machines).carryingTextSize(textSizing)
        }
    }
}

/// `waitingSheet(item:)`: reads `Machines` where the sheet is attached and passes it on.
private struct WaitingSheetItem<Item: Identifiable, Sheet: View>: ViewModifier {
    @Environment(Machines.self) private var machines: Machines?
    @Environment(\.textSizing) private var textSizing
    @Binding var item: Item?
    let onDismiss: (() -> Void)?
    @ViewBuilder let sheet: (Item) -> Sheet

    func body(content: Content) -> some View {
        content.sheet(item: $item, onDismiss: onDismiss) { item in
            sheet(item).carrying(machines).carryingTextSize(textSizing)
        }
    }
}

#if os(macOS)
private struct NativeWaitingSheet: ViewModifier {
    @Environment(Machines.self) private var machines
    @Environment(\.dismiss) private var dismiss

    func body(content: Content) -> some View {
        content.safeAreaInset(edge: .bottom, spacing: 0) {
            WaitingBar(review: { item in
                dismiss()
                machines.request(item.session.id, on: item.connection)
            }, inbox: {
                dismiss()
                machines.requestedInbox = true
            })
        }
    }
}
#endif

/// Keeps the app icon's badge at the number of sessions waiting for you. Its own
/// view, reading session summaries only: in the app's body it re-ran the whole
/// app on every message a waiting session got.
struct WaitingBadge: View {
    /// Passed in: it sits outside the views the app hands `Machines` to.
    let machines: Machines
    @Environment(\.scenePhase) private var scenePhase

    var body: some View {
        let connected = machines.all.filter { $0.state == .connected }
        let waiting = connected.reduce(0) { $0 + $1.approvalSessions.count }
        Color.clear
            .onChange(of: [waiting, connected.count], initial: true) { _, counts in
                guard scenePhase == .active, counts[1] > 0 else { return }
                Task { try? await UNUserNotificationCenter.current().setBadgeCount(counts[0]) }
            }
    }
}

/// The dependent sessions attached to an Inbox card on iOS and macOS.
struct InboxUnblocks: View {
    let waitingOn: [String]
    let connection: DaemonConnection
    let open: (String) -> Void
    @State private var expanded = false

    static func caption(waitingOn: [String]) -> String? {
        waitingOn.isEmpty ? nil : "Unblocks \(waitingOn.count + 1) agents"
    }

    var body: some View {
        if let caption = Self.caption(waitingOn: waitingOn) {
            DisclosureGroup(isExpanded: $expanded) {
                if expanded {
                    VStack(alignment: .leading, spacing: 6) {
                        ForEach(waitingOn, id: \.self) { id in
                            if let session = connection.session(id) {
                                Button {
                                    open(id)
                                } label: {
                                    Text("\(session.agent.displayName) · \(session.name ?? session.title ?? session.repoName)")
                                }
                                .buttonStyle(.plain)
                            }
                        }
                    }
                    .frame(maxWidth: .infinity, alignment: .leading)
                }
            } label: {
                Text(caption)
                    .foregroundStyle(.secondary)
            }
            .font(.caption)
        }
    }
}
