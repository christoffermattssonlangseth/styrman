// Inbox: one text-first list of everything that needs you across all connected Macs —
// open approvals and questions first, then agents waiting with their latest answer,
// each with an inline reply box and a Done button that hides it until it changes again.

import SwiftUI

/// Remembers which sessions the user dismissed from the Inbox (`updatedMs` at the
/// time they tapped Done). A session reappears as soon as its `updatedMs` advances.
struct InboxCleared: Equatable {
    static let defaultsKey = "inbox.cleared"

    private(set) var timestamps: [String: Int64]

    init(timestamps: [String: Int64] = [:]) {
        self.timestamps = timestamps
    }

    static func load(from defaults: UserDefaults = .standard) -> InboxCleared {
        guard let raw = defaults.dictionary(forKey: defaultsKey) else {
            return InboxCleared()
        }
        var map: [String: Int64] = [:]
        for (k, v) in raw {
            if let n = v as? NSNumber {
                map[k] = n.int64Value
            }
        }
        return InboxCleared(timestamps: map)
    }

    func save(to defaults: UserDefaults = .standard) {
        let boxed = timestamps.mapValues { NSNumber(value: $0) }
        defaults.set(boxed, forKey: Self.defaultsKey)
    }

    func isCleared(sessionId: String, updatedMs: Int64) -> Bool {
        guard let seen = timestamps[sessionId] else { return false }
        return updatedMs <= seen
    }

    mutating func markDone(sessionId: String, updatedMs: Int64, saveTo defaults: UserDefaults? = .standard) {
        timestamps[sessionId] = updatedMs
        if let defaults { save(to: defaults) }
    }
}

/// Two-line labeling for Inbox cards and Digest rows so the repo is always prominent.
enum InboxLabel {
    /// Folder's last path component, or nil when `cwd` is missing/root.
    static func repo(cwd: String?) -> String? {
        guard let raw = cwd?.trimmingCharacters(in: .whitespacesAndNewlines), !raw.isEmpty else {
            return nil
        }
        let stripped = raw.count > 1 ? raw.trimmingCharacters(in: CharacterSet(charactersIn: "/")) : raw
        guard !stripped.isEmpty, stripped != "/" else { return nil }
        let last = (stripped as NSString).lastPathComponent
        return (last.isEmpty || last == "/") ? nil : last
    }

    private static func sessionTitle(_ session: SessionSummary) -> String? {
        if let name = session.name?.trimmingCharacters(in: .whitespacesAndNewlines), !name.isEmpty {
            return name
        }
        if let title = session.title?.trimmingCharacters(in: .whitespacesAndNewlines), !title.isEmpty {
            return title
        }
        return nil
    }

    /// Line 1: repo name from `cwd`, falling back to session name/title (or agent name).
    static func primary(_ session: SessionSummary) -> String {
        if let r = repo(cwd: session.cwd) { return r }
        if let t = sessionTitle(session) { return t }
        return session.agent.displayName
    }

    /// Line 2 (before the relative time): agent · session name/title (when different from
    /// repo) · machine name (when several machines are paired).
    static func secondary(_ session: SessionSummary, machine: String? = nil) -> String {
        var parts = [session.agent.displayName]
        if let r = repo(cwd: session.cwd),
           let t = sessionTitle(session),
           t.caseInsensitiveCompare(r) != .orderedSame {
            parts.append(t)
        }
        if let m = machine?.trimmingCharacters(in: .whitespacesAndNewlines), !m.isEmpty {
            parts.append(m)
        }
        return parts.joined(separator: " · ")
    }
}

/// Pure filtering and ordering for the Inbox list.
enum InboxFilter {
    static func visible(
        _ sessions: [SessionSummary],
        openPermissions: Set<String> = [],
        cleared: InboxCleared
    ) -> [SessionSummary] {
        sessions
            .filter { s in
                s.shared
                    && s.status != .done
                    && s.status.needsUser
                    && !cleared.isCleared(sessionId: s.id, updatedMs: s.updatedMs)
                    // Helpers and workers answer other agents: here only when they ask you.
                    && ((s.helperOf == nil && !s.worker) || s.status == .needsApproval || openPermissions.contains(s.id))
            }
            .sorted { a, b in
                let aUrgent = openPermissions.contains(a.id) || a.status == .needsApproval
                let bUrgent = openPermissions.contains(b.id) || b.status == .needsApproval
                if aUrgent != bUrgent { return aUrgent }
                if a.updatedMs != b.updatedMs { return a.updatedMs > b.updatedMs }
                return a.id < b.id
            }
    }
}

struct InboxView: View {
    @Environment(Machines.self) private var machines
    let open: (String) -> Void

    @State private var cleared = InboxCleared.load()

    private var connectedSessions: [SessionSummary] {
        machines.all
            .filter { $0.state == .connected }
            .flatMap(\.sessions)
    }

    private var openPermissionIds: Set<String> {
        var ids = Set<String>()
        for s in connectedSessions {
            let tl = machines.connection(for: s.id).timeline(for: s.id)
            if !tl.openPermissions.isEmpty {
                ids.insert(s.id)
            }
        }
        return ids
    }

    private var items: [SessionSummary] {
        InboxFilter.visible(
            connectedSessions,
            openPermissions: openPermissionIds,
            cleared: cleared
        )
    }

    private var digestEntries: [(item: DigestItem, session: SessionSummary?)] {
        machines.digestItems
    }

    var body: some View {
        Group {
            if items.isEmpty && digestEntries.isEmpty {
                emptyState
            } else {
                ScrollView {
                    LazyVStack(spacing: 16) {
                        if !digestEntries.isEmpty {
                            digestSection
                        }
                        ForEach(items) { session in
                            let connection = machines.connection(for: session.id)
                            let machineName = machines.several && !connection.host.isEmpty ? connection.host : nil
                            InboxCard(
                                session: session,
                                machine: machineName,
                                open: { open(session.id) },
                                markDone: {
                                    withAnimation(.snappy(duration: 0.22)) {
                                        cleared.markDone(sessionId: session.id, updatedMs: session.updatedMs)
                                    }
                                }
                            )
                            .environment(connection)
                        }
                    }
                    .padding(.horizontal, 16)
                    .padding(.vertical, 18)
                    .frame(maxWidth: 720)
                    .frame(maxWidth: .infinity)
                }
            }
        }
        .background(Theme.canvas)
        .navigationTitle("Inbox")
        .onAppear { cleared = InboxCleared.load() }
    }

    private var digestSection: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack {
                Text("While you were away")
                    .font(.subheadline.weight(.semibold))
                    .foregroundStyle(Theme.textSecondary)
                Spacer()
                Button("Clear") {
                    withAnimation(.snappy(duration: 0.22)) {
                        machines.clearDigest()
                    }
                }
                .font(.footnote.weight(.medium))
                .foregroundStyle(Theme.textSecondary)
                .buttonStyle(.plain)
            }
            .padding(.horizontal, 4)

            VStack(spacing: 0) {
                ForEach(Array(digestEntries.enumerated()), id: \.element.item.id) { idx, entry in
                    if idx > 0 {
                        Divider().padding(.leading, 16)
                    }
                    let conn = machines.connection(for: entry.item.session)
                    let machineName = machines.several && !conn.host.isEmpty ? conn.host : nil
                    DigestRow(item: entry.item, session: entry.session, machine: machineName) {
                        open(entry.item.session)
                    }
                }
            }
            .background(Theme.surface, in: RoundedRectangle(cornerRadius: 18, style: .continuous))
            .overlay(
                RoundedRectangle(cornerRadius: 18, style: .continuous)
                    .strokeBorder(Theme.hairline, lineWidth: 1)
            )
        }
    }

    private var emptyState: some View {
        VStack(spacing: 10) {
            Image(systemName: "checkmark.circle")
                .font(.system(size: 36, weight: .light))
                .foregroundStyle(Theme.textSecondary.opacity(0.7))
            Text("Nothing needs you")
                .font(.title3.weight(.semibold))
                .foregroundStyle(Theme.textPrimary)
            Text("Open approvals, questions, and answers waiting for a reply appear here.")
                .font(.subheadline)
                .foregroundStyle(Theme.textSecondary)
                .multilineTextAlignment(.center)
                .frame(maxWidth: 300)
        }
        .padding(32)
        .frame(maxWidth: .infinity, maxHeight: .infinity)
    }
}

/// One session's card in the Inbox: header, open permission or latest answer, and
/// an inline reply box.
private struct InboxCard: View {
    @Environment(DaemonConnection.self) private var connection
    let session: SessionSummary
    let machine: String?
    let open: () -> Void
    let markDone: () -> Void

    @State private var reply = ""
    @State private var expanded = false
    @State private var sent = false
    @State private var pickedStepsFor: String? = nil

    private var timeline: SessionTimeline {
        connection.timeline(for: session.id)
    }

    private var openPermission: PermissionItem? {
        timeline.openPermissions.last
    }

    private var latestAnswer: String? {
        for item in timeline.items.reversed() {
            if case .assistant(_, let text, _) = item { return text }
        }
        return nil
    }

    private var updatedDate: Date {
        Date(timeIntervalSince1970: Double(session.updatedMs) / 1000)
    }

    private var canSend: Bool {
        session.acceptsPrompts
            && !reply.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
    }

    private func send() {
        let trimmed = reply.trimmingCharacters(in: .whitespacesAndNewlines)
        guard session.acceptsPrompts, !trimmed.isEmpty else { return }
        if connection.sendPrompt(session: session.id, text: trimmed) {
            reply = ""
            withAnimation(.snappy(duration: 0.2)) { sent = true }
        }
    }

    var body: some View {
        let permission = openPermission
        let tint = Theme.color(for: session.agent)

        VStack(alignment: .leading, spacing: 14) {
            header(tint: tint)

            if let p = permission {
                Group {
                    if p.isQuestion {
                        QuestionCard(item: p, sessionId: session.id, pinned: true)
                    } else if p.isTerminalWait {
                        TerminalWaitingCard(item: p, sessionId: session.id, agent: session.agent)
                    } else {
                        PermissionCard(
                            item: p,
                            title: displayTitle(p.tool, cwd: session.cwd),
                            sessionId: session.id,
                            cwd: session.cwd,
                            pinned: true
                        )
                    }
                }
                .id(p.request)
            } else {
                answerBody
            }

            if session.acceptsPrompts {
                replyBar
            }
        }
        .padding(16)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(Theme.surface, in: RoundedRectangle(cornerRadius: 18, style: .continuous))
        .overlay(
            RoundedRectangle(cornerRadius: 18, style: .continuous)
                .strokeBorder(permission != nil ? Theme.attention.opacity(0.45) : Theme.hairline, lineWidth: 1)
        )
        .onChange(of: session.updatedMs) { _, _ in
            if sent { sent = false }
        }
    }

    private func header(tint: Color) -> some View {
        VStack(alignment: .leading, spacing: 3) {
            HStack(spacing: 8) {
                Circle()
                    .fill(tint)
                    .frame(width: 8, height: 8)
                Text(InboxLabel.primary(session))
                    .font(.subheadline.weight(.semibold))
                    .foregroundStyle(Theme.textPrimary)
                    .lineLimit(1)
                Spacer(minLength: 8)
                Button(action: markDone) {
                    Image(systemName: "checkmark")
                        .font(.caption.weight(.semibold))
                        .foregroundStyle(Theme.textSecondary)
                        .frame(width: 28, height: 28)
                        .background(Theme.bubble, in: Circle())
                }
                .buttonStyle(.plain)
                .accessibilityLabel("Done")
                .help("Hide until this session updates")

                Button("Open", action: open)
                    .font(.caption.weight(.semibold))
                    .buttonStyle(.bordered)
                    .controlSize(.small)
            }

            HStack(spacing: 4) {
                Text(InboxLabel.secondary(session, machine: machine))
                    .lineLimit(1)
                    .truncationMode(.tail)
                Text("·")
                Text(updatedDate, format: .relative(presentation: .named))
                    .lineLimit(1)
                    .fixedSize(horizontal: true, vertical: false)
            }
            .font(.caption)
            .foregroundStyle(Theme.textSecondary)
        }
    }

    @ViewBuilder
    private var answerBody: some View {
        if let text = latestAnswer, !text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            let parsed = NextSteps.split(text)
            let bodyText = (!parsed.steps.isEmpty && !parsed.body.isEmpty) ? parsed.body : text
            let needsMore = bodyText.count > 320 || bodyText.components(separatedBy: .newlines).count > 7
            let showSteps = !parsed.steps.isEmpty
                && session.acceptsPrompts
                && session.status != .working
                && pickedStepsFor != text
                && !sent
            VStack(alignment: .leading, spacing: 8) {
                ReplyText(raw: bodyText, selectable: true)
                    .lineLimit(expanded ? nil : 8)
                    .frame(maxHeight: expanded ? nil : 210, alignment: .top)
                    .clipped()
                if needsMore {
                    Button(expanded ? "Less" : "More") {
                        withAnimation(.snappy(duration: 0.2)) { expanded.toggle() }
                    }
                    .font(.footnote.weight(.medium))
                    .foregroundStyle(Theme.textSecondary)
                    .buttonStyle(.plain)
                }
                if showSteps {
                    NextStepsBar(steps: parsed.steps, agent: session.agent) { step in
                        if connection.sendPrompt(session: session.id, text: step) {
                            withAnimation(.snappy(duration: 0.2)) {
                                pickedStepsFor = text
                                sent = true
                            }
                        }
                    }
                    .padding(.top, 2)
                    .transition(.opacity)
                }
            }
        } else {
            let fallback = session.activity?.trimmingCharacters(in: .whitespacesAndNewlines)
            Text((fallback?.isEmpty == false ? fallback! : "Waiting for you"))
                .font(.callout)
                .foregroundStyle(Theme.textSecondary)
        }
    }

    private var replyBar: some View {
        VStack(alignment: .leading, spacing: 6) {
            if sent {
                Label("Sent", systemImage: "checkmark.circle.fill")
                    .font(.footnote.weight(.medium))
                    .foregroundStyle(Theme.live)
                    .transition(.opacity)
            }
            HStack(alignment: .bottom, spacing: 8) {
                TextField("Reply to \(session.agent.displayName)…", text: $reply, axis: .vertical)
                    .textFieldStyle(.plain)
                    .font(.callout)
                    .foregroundStyle(Theme.textPrimary)
                    .lineLimit(1...5)
                    .padding(.horizontal, 12)
                    .padding(.vertical, 8)
                    .background(Theme.bubble, in: RoundedRectangle(cornerRadius: 14, style: .continuous))
                    .onChange(of: reply) { _, new in
                        if !new.isEmpty, sent { sent = false }
                    }
                    #if targetEnvironment(macCatalyst)
                    .onChange(of: reply) { old, new in
                        guard ReturnKey.typed(old: old, new: new), !ReturnKey.newLineHeld else { return }
                        reply = old
                        send()
                    }
                    #endif
                Button(action: send) {
                    Image(systemName: "arrow.up")
                        .font(.footnote.weight(.bold))
                        .foregroundStyle(canSend ? Theme.onSolid : Theme.textSecondary)
                        .frame(width: 32, height: 32)
                        .background(canSend ? Theme.solid : Theme.bubble, in: Circle())
                }
                .buttonStyle(.plain)
                .disabled(!canSend)
                .accessibilityLabel("Send reply")
            }
        }
    }
}

/// One row in the "While you were away" section: session label, activity summary,
/// and the first lines of its latest answer. Tap opens the session.
private struct DigestRow: View {
    let item: DigestItem
    let session: SessionSummary?
    let machine: String?
    let open: () -> Void

    private var primaryLabel: String {
        if let session { return InboxLabel.primary(session) }
        return item.session
    }

    private var secondaryLabel: String? {
        if let session { return InboxLabel.secondary(session, machine: machine) }
        if let m = machine?.trimmingCharacters(in: .whitespacesAndNewlines), !m.isEmpty {
            return m
        }
        return nil
    }

    private var summary: String {
        item.summaryLine
    }

    private var answerPreview: String? {
        guard let raw = item.lastAnswer?.trimmingCharacters(in: .whitespacesAndNewlines),
              !raw.isEmpty else { return nil }
        let parsed = NextSteps.split(raw)
        let text = (!parsed.steps.isEmpty && !parsed.body.isEmpty) ? parsed.body : raw
        return text.trimmingCharacters(in: .whitespacesAndNewlines)
    }

    var body: some View {
        Button(action: open) {
            VStack(alignment: .leading, spacing: 6) {
                VStack(alignment: .leading, spacing: 3) {
                    HStack(spacing: 8) {
                        if let session {
                            Circle()
                                .fill(Theme.color(for: session.agent))
                                .frame(width: 8, height: 8)
                        }
                        Text(primaryLabel)
                            .font(.subheadline.weight(.semibold))
                            .foregroundStyle(Theme.textPrimary)
                            .lineLimit(1)
                        Spacer(minLength: 8)
                        Image(systemName: "chevron.right")
                            .font(.caption2.weight(.semibold))
                            .foregroundStyle(Theme.textSecondary.opacity(0.6))
                    }

                    HStack(spacing: 4) {
                        if let secondary = secondaryLabel {
                            Text(secondary)
                                .lineLimit(1)
                                .truncationMode(.tail)
                            Text("·")
                        }
                        Text(Date(timeIntervalSince1970: Double(item.lastMs) / 1000),
                             format: .relative(presentation: .named))
                            .lineLimit(1)
                            .fixedSize(horizontal: true, vertical: false)
                    }
                    .font(.caption)
                    .foregroundStyle(Theme.textSecondary)
                }
                if !summary.isEmpty {
                    Text(summary)
                        .font(.caption)
                        .foregroundStyle(Theme.textSecondary)
                        .lineLimit(1)
                }
                if let answer = answerPreview, !answer.isEmpty {
                    Text(LivePreviewRow.formatted(answer)) // `code` and **bold**, not raw marks
                        .font(.callout)
                        .foregroundStyle(Theme.textPrimary)
                        .lineLimit(3)
                        .multilineTextAlignment(.leading)
                }
            }
            .padding(.horizontal, 16)
            .padding(.vertical, 12)
            .frame(maxWidth: .infinity, alignment: .leading)
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
    }
}
