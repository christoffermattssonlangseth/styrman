// BriefView: one pinned goal in the user's own words, open decisions on top,
// and one signed row per participating agent (lead + helpers) showing which
// revision it is working from and its latest answer.

import SwiftUI

/// How a member agent's last-received brief revision compares to the current goal.
enum BriefRevState: Equatable, Sendable {
    case none
    case notSent(current: Int)
    case behind(sent: Int, current: Int)
    case workingOnLatest(rev: Int, hasAnswer: Bool)
    case current(rev: Int)
    case tracked(sent: Int?, pickedUp: Int?, answered: Int?, current: Int)

    var badgeText: String? {
        switch self {
        case .none: nil
        case .notSent: "not sent"
        case .behind(let sent, _): "rev \(sent)"
        case .workingOnLatest(let rev, _): "rev \(rev)"
        case .current(let rev): "rev \(rev)"
        case .tracked(let sent, let pickedUp, let answered, let current):
            if let pickedUp {
                if pickedUp < current { "rev \(pickedUp) · behind by \(current - pickedUp)" }
                else if answered == pickedUp { "rev \(pickedUp) · picked up · answered" }
                else { "rev \(pickedUp) · picked up" }
            } else if let sent {
                "rev \(sent) · pickup unknown"
            } else {
                "pickup unknown"
            }
        }
    }

    /// True when the revision this agent is working from is behind.
    var isStale: Bool {
        switch self {
        case .notSent, .behind: true
        case .none, .workingOnLatest, .current: false
        case .tracked(_, let pickedUp, _, let current):
            pickedUp.map { $0 < current } ?? false
        }
    }

    var note: String? {
        switch self {
        case .none, .current:
            nil
        case .notSent(let current):
            "rev \(current) not sent yet"
        case .behind(let sent, let current):
            "working from rev \(sent) — rev \(current) not sent yet"
        case .workingOnLatest(let rev, let hasAnswer):
            hasAnswer ? "rev \(rev) sent; answer below may predate it" : nil
        case .tracked(let sent, let pickedUp, let answered, let current):
            if pickedUp == current {
                answered == current ? nil : "Awaiting a reply after rev \(current)"
            } else if let sent, let pickedUp, sent > pickedUp {
                "rev \(sent) sent · awaiting pickup"
            } else if sent != nil && pickedUp == nil {
                nil
            } else {
                "rev \(current) not sent yet"
            }
        }
    }

    var previousRevision: Int? {
        guard case .tracked(_, let pickedUp, _, let current) = self,
              let revision = pickedUp, revision < current else { return nil }
        return revision
    }
}

/// Pure helpers for Goal Brief membership, send targets, and revision staleness.
extension BriefModel {
    /// Running agents that could join the work: shared, taking messages, not already
    /// in it; the same repo first.
    static func candidates(lead: SessionSummary?, members: [SessionSummary], in sessions: [SessionSummary]) -> [SessionSummary] {
        let ids = Set(members.map(\.id))
        return sessions
            .filter { $0.shared && $0.acceptsPrompts && $0.status != .done && !ids.contains($0.id) }
            .sorted { a, b in
                let sameA = a.cwd == lead?.cwd, sameB = b.cwd == lead?.cwd
                if sameA != sameB { return sameA }
                return a.updatedMs > b.updatedMs
            }
    }

    /// Member session ids that can receive the goal text as a user message.
    static func sendTargets(for members: [SessionSummary]) -> [String] {
        members.filter(\.acceptsPrompts).map(\.id)
    }

    /// Revision status for one member relative to `brief`.
    static func revState(brief: Brief?, member: SessionSummary, hasAnswer: Bool) -> BriefRevState {
        guard let brief else { return .none }
        if let adoption = brief.adoption {
            return .tracked(
                sent: brief.sent[member.id],
                pickedUp: adoption.pickedUp[member.id],
                answered: adoption.answered[member.id],
                current: brief.rev
            )
        }
        guard let sentRev = brief.sent[member.id] else {
            return .notSent(current: brief.rev)
        }
        if sentRev < brief.rev {
            return .behind(sent: sentRev, current: brief.rev)
        }
        if member.status == .working {
            return .workingOnLatest(rev: sentRev, hasAnswer: hasAnswer)
        }
        return .current(rev: sentRev)
    }

    static func title(lead: SessionSummary?) -> String {
        lead?.repoName ?? "Brief"
    }

    static let sideBySideMinWidth: CGFloat = 700

    /// Show member rows as equal side-by-side columns when there are at least two
    /// agents and enough width (Mac, iPad, landscape).
    static func usesColumns(memberCount: Int, availableWidth: CGFloat) -> Bool {
        memberCount >= 2 && availableWidth >= sideBySideMinWidth
    }
}

enum BriefDiff {
    static let maxLines = 12
    static let maxLineLength = 120
    private static let comparisonLimit = 160

    static func preview(from old: String, to new: String) -> String? {
        var before = old.split(omittingEmptySubsequences: false, whereSeparator: \.isNewline)[...]
        var after = new.split(omittingEmptySubsequences: false, whereSeparator: \.isNewline)[...]
        while let first = before.first, first == after.first {
            before.removeFirst()
            after.removeFirst()
        }
        while let last = before.last, last == after.last {
            before.removeLast()
            after.removeLast()
        }
        let truncatedInput = before.count > comparisonLimit || after.count > comparisonLimit
        let oldLines = Array(before.prefix(comparisonLimit))
        let newLines = Array(after.prefix(comparisonLimit))
        let changes = newLines.difference(from: oldLines)
        var removals = Set<Int>()
        var insertions = Set<Int>()
        for change in changes {
            switch change {
            case .remove(let offset, _, _): removals.insert(offset)
            case .insert(let offset, _, _): insertions.insert(offset)
            }
        }

        var preview: [String] = []
        var oldIndex = 0
        var newIndex = 0
        while (oldIndex < oldLines.count || newIndex < newLines.count), preview.count < maxLines {
            if removals.contains(oldIndex) {
                preview.append(line("- ", oldLines[oldIndex]))
                oldIndex += 1
            } else if insertions.contains(newIndex) {
                preview.append(line("+ ", newLines[newIndex]))
                newIndex += 1
            } else {
                oldIndex += 1
                newIndex += 1
            }
        }
        if truncatedInput || removals.contains(where: { $0 >= oldIndex })
            || insertions.contains(where: { $0 >= newIndex }) {
            if preview.count == maxLines { preview.removeLast() }
            preview.append("…")
        }
        return preview.isEmpty ? nil : preview.joined(separator: "\n")
    }

    private static func line(_ prefix: String, _ text: Substring) -> String {
        let limit = maxLineLength - prefix.count
        return prefix + (text.count > limit ? String(text.prefix(limit - 1)) + "…" : String(text))
    }
}

struct BriefView: View {
    @Environment(Machines.self) private var machines
    let session: String
    let open: (String) -> Void
    // Watch acquisition creates missing timelines. Publishing the target makes
    // those timelines visible to the body without observing the registry.
    @State private var watchedMembers: (connection: DaemonConnection, ids: Set<String>)?

    private var connection: DaemonConnection {
        machines.connection(for: session)
    }

    private var members: [SessionSummary] {
        BriefModel.members(lead: session, in: connection.sessions, brief: connection.briefs[session])
    }

    private var candidates: [SessionSummary] {
        BriefModel.candidates(lead: leadSession, members: members, in: connection.sessions)
    }

    private var leadSession: SessionSummary? {
        members.first { $0.id == session }
    }

    private var brief: Brief? {
        connection.briefs[session]
    }

    private var openDecisions: [(member: SessionSummary, permission: PermissionItem)] {
        members.flatMap { member in
            (memberTimeline(member.id)?.openPermissions ?? []).map { (member, $0) }
        }
    }

    private func memberTimeline(_ id: String) -> SessionTimeline? {
        guard let watchedMembers, watchedMembers.connection === connection,
              watchedMembers.ids.contains(id) else { return nil }
        return watchedMembers.connection.existingTimeline(for: id)
    }

    private func syncMemberWatches(connection: DaemonConnection, ids: Set<String>) {
        let previous = watchedMembers
        let previousIDs = previous?.ids ?? []
        let sameConnection = previous?.connection === connection
        if sameConnection, previousIDs == ids { return }
        if let previous {
            let removed = sameConnection ? previousIDs.subtracting(ids) : previousIDs
            for id in removed {
                previous.connection.unwatch(id)
            }
        }
        let added = sameConnection ? ids.subtracting(previousIDs) : ids
        for id in added { connection.watch(id) }
        watchedMembers = (connection, ids)
    }

    var body: some View {
        let connection = connection
        let memberIDs = Set(members.map(\.id))
        GeometryReader { proxy in
            if BriefModel.usesColumns(memberCount: members.count, availableWidth: proxy.size.width) {
                wideBody
            } else {
                stackedBody
            }
        }
        .background(Theme.canvas)
        .navigationTitle(BriefModel.title(lead: leadSession))
        .onAppear { syncMemberWatches(connection: connection, ids: memberIDs) }
        .onChange(of: memberIDs) { _, ids in syncMemberWatches(connection: connection, ids: ids) }
        .onChange(of: ObjectIdentifier(connection)) { _, _ in
            syncMemberWatches(connection: connection, ids: memberIDs)
        }
        .onDisappear {
            guard let watchedMembers else { return }
            for id in watchedMembers.ids { watchedMembers.connection.unwatch(id) }
            self.watchedMembers = nil
        }
    }

    private var stackedBody: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 18) {
                if !openDecisions.isEmpty {
                    decisionsSection
                }

                BriefGoalCard(
                    session: session,
                    brief: brief,
                    members: members
                )
                .environment(connection)

                if members.isEmpty {
                    emptyMembers
                } else {
                    membersSection
                }
            }
            .padding(.horizontal, 16)
            .padding(.vertical, 18)
            .frame(maxWidth: 740)
            .frame(maxWidth: .infinity)
        }
    }

    private var wideBody: some View {
        VStack(alignment: .leading, spacing: 18) {
            if !openDecisions.isEmpty {
                decisionsSection
            }

            BriefGoalCard(
                session: session,
                brief: brief,
                members: members
            )
            .environment(connection)

            VStack(alignment: .leading, spacing: 12) {
                membersHeader

                HStack(alignment: .top, spacing: 14) {
                    ForEach(members) { member in
                        ScrollView {
                            BriefMemberRow(
                                member: member,
                                timeline: memberTimeline(member.id),
                                brief: brief,
                                isHelper: member.id != session,
                                open: { open(member.id) }
                            )
                            .environment(connection)
                        }
                        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .top)
                    }
                }
            }
            .frame(maxHeight: .infinity, alignment: .top)
        }
        .padding(.horizontal, 16)
        .padding(.vertical, 18)
        .frame(maxWidth: 1400, maxHeight: .infinity, alignment: .top)
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .top)
    }

    private var decisionsSection: some View {
        VStack(alignment: .leading, spacing: Theme.Spacing.sm) {
            Text("Needs approval")
                .font(.caption.weight(.semibold))
                .foregroundStyle(Theme.attention)
                .padding(.horizontal, 4)

            ForEach(openDecisions, id: \.permission.request) { entry in
                BriefDecisionCard(
                    member: entry.member,
                    isHelper: entry.member.id != session,
                    permission: entry.permission,
                    open: { open(entry.member.id) }
                )
                .environment(connection)
            }
        }
    }

    @ViewBuilder private var membersHeader: some View {
        HStack {
            Text("Agents")
                .font(.caption.weight(.semibold))
                .foregroundStyle(Theme.textSecondary)
            Spacer()
            if let brief, let adoption = brief.adoption, adoption.resendSupported == true,
               members.contains(where: { member in
                   guard member.acceptsPrompts, member.status != .done,
                         brief.sent[member.id] != nil, let pickedUp = adoption.pickedUp[member.id] else { return false }
                   return pickedUp < brief.rev
               }) {
                Button("Resend to lagging") { connection.resendBrief(session: session) }
                    .font(.caption.weight(.semibold))
                    .disabled(connection.state != .connected)
            }
            if let brief, !candidates.isEmpty {
                // Joining = being sent the goal: the brief remembers who has it.
                Menu {
                    ForEach(candidates) { s in
                        Button("\(s.agent.displayName) · \(s.name ?? s.repoName)") {
                            connection.setBrief(session: session, text: brief.text, sendTo: [s.id], revision: brief.rev)
                        }
                    }
                } label: {
                    Label("Add agent", systemImage: "plus")
                        .font(.caption.weight(.semibold))
                }
                .help("Send the goal to another running agent; it joins this work")
            }
        }
        .padding(.horizontal, 4)

        if let result = connection.briefResendResults[session] {
            VStack(alignment: .leading, spacing: 4) {
                Text(result.summary)
                ForEach(result.skipped) { skipped in
                    let name = members.first { $0.id == skipped.member }.map(memberLabel) ?? skipped.member
                    Text("\(name) · \(skipped.reason)")
                }
            }
            .font(.caption)
            .foregroundStyle(Theme.textSecondary)
            .padding(.horizontal, 4)
        }
    }

    private var membersSection: some View {
        VStack(alignment: .leading, spacing: 12) {
            membersHeader

            ForEach(members) { member in
                BriefMemberRow(
                    member: member,
                    timeline: memberTimeline(member.id),
                    brief: brief,
                    isHelper: member.id != session,
                    open: { open(member.id) }
                )
                .environment(connection)
            }
        }
    }

    private var emptyMembers: some View {
        Text("This session is no longer available.")
            .font(.callout)
            .foregroundStyle(Theme.textSecondary)
            .frame(maxWidth: .infinity, alignment: .center)
            .padding(.vertical, 24)
    }
}

/// Open approval or question from one member agent, pinned at the top of the Brief.
private struct BriefDecisionCard: View {
    @Environment(DaemonConnection.self) private var connection
    let member: SessionSummary
    let isHelper: Bool
    let permission: PermissionItem
    let open: () -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: Theme.Spacing.md) {
            HStack(spacing: Theme.Spacing.sm) {
                AgentSquareAvatar(agent: member.agent, size: 32, radius: 9)
                Text(memberLabel(member))
                    .font(.headline.weight(.semibold))
                    .foregroundStyle(Theme.textPrimary)
                    .lineLimit(1)
                if isHelper {
                    HelperTag()
                }
                Spacer(minLength: Theme.Spacing.sm)
                Button(action: open) {
                    Text("Open chat")
                        .font(.caption.weight(.semibold))
                        .foregroundStyle(Theme.textPrimary)
                        .padding(.horizontal, 10).padding(.vertical, 6)
                        .background(Theme.bubble, in: RoundedRectangle(cornerRadius: Theme.Radius.control, style: .continuous))
                }
                .buttonStyle(.plain)
            }

            Divider().overlay(Theme.hairline)

            Group {
                if permission.isQuestion {
                    QuestionCard(item: permission, sessionId: member.id, pinned: true)
                } else if permission.isTerminalWait {
                    TerminalWaitingCard(item: permission, sessionId: member.id, agent: member.agent)
                } else {
                    PermissionCard(
                        item: permission,
                        title: displayTitle(permission.tool, cwd: member.cwd),
                        sessionId: member.id,
                        cwd: member.cwd,
                        pinned: true,
                        embedded: true
                    )
                }
            }
            .id(permission.request)
        }
        .padding(Theme.Spacing.lg)
        .frame(maxWidth: .infinity, alignment: .leading)
        .styrmanCard(accentBar: Theme.attention)
    }
}

/// The pinned goal card: displays the user's goal text and revision metadata,
/// or a multi-line editor to write/amend it.
private struct BriefGoalCard: View {
    @Environment(DaemonConnection.self) private var connection
    let session: String
    let brief: Brief?
    let members: [SessionSummary]

    @State private var editing = false
    @State private var draft = ""
    @State private var draftRevision = 0
    @FocusState private var focused: Bool

    private var sendTargets: [SessionSummary] {
        members.filter(\.acceptsPrompts)
    }

    private var canSave: Bool {
        let trimmed = draft.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty, connection.state == .connected, connection.briefsSupported else {
            return false
        }
        if let brief, trimmed == brief.text.trimmingCharacters(in: .whitespacesAndNewlines) {
            return false
        }
        return true
    }

    private var sendHint: String {
        if !connection.briefsSupported {
            return "Update Styrman on this Mac to save briefs."
        }
        if connection.state != .connected {
            return "Reconnect to your Mac to save."
        }
        let names = sendTargets.map(\.agent.displayName)
        if names.isEmpty {
            return brief == nil ? "Saves as rev 1" : "Saves as rev \((brief?.rev ?? 0) + 1)"
        }
        return "Sends to " + names.joined(separator: ", ")
    }

    private func beginEdit() {
        draftRevision = brief?.rev ?? 0
        draft = brief?.text ?? ""
        editing = true
        focused = true
    }

    private func cancelEdit() {
        draft = brief?.text ?? ""
        editing = false
        focused = false
    }

    private func save() {
        let trimmed = draft.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return }
        let targetIds = BriefModel.sendTargets(for: members)
        if connection.setBrief(session: session, text: trimmed, sendTo: targetIds, revision: draftRevision) {
            editing = false
            focused = false
        }
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            if let brief, !editing {
                displayBody(brief)
            } else {
                editorBody
            }
            if let brief {
                let spend = GoalSpend(lead: session, members: members, priorLeads: brief.priorLeads ?? [])
                Text(spend.line)
                    .font(.subheadline.weight(.medium))
                Text("\(CostFormat.tokens(spend.totalTokens)) tokens · estimated at API rates")
                    .font(.caption)
                    .foregroundStyle(Theme.textSecondary)
                if let budget = brief.goalBudget {
                    GoalBudgetEditor(session: session, budget: budget)
                }
                if let permit = brief.permit {
                    GoalPermitCard(session: session, permit: permit,
                                   leadEnded: members.first { $0.id == session }?.status == .done)
                }
            }
        }
        .padding(Theme.Spacing.lg)
        .frame(maxWidth: .infinity, alignment: .leading)
        .styrmanCard()
    }

    private func displayBody(_ brief: Brief) -> some View {
        let updatedDate = Date(timeIntervalSince1970: Double(brief.updatedMs) / 1000)
        return VStack(alignment: .leading, spacing: Theme.Spacing.sm) {
            HStack(spacing: Theme.Spacing.sm) {
                Text("Goal")
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(Theme.textSecondary)
                Text("rev \(brief.rev) · edited \(updatedDate, format: .relative(presentation: .named))")
                    .font(.caption)
                    .foregroundStyle(Theme.textSecondary)
                    .lineLimit(1)
                Spacer(minLength: Theme.Spacing.sm)
                Button(action: beginEdit) {
                    Text("Edit")
                        .font(.caption.weight(.semibold))
                        .foregroundStyle(Theme.textPrimary)
                        .padding(.horizontal, 10).padding(.vertical, 5)
                        .background(Theme.bubble, in: RoundedRectangle(cornerRadius: Theme.Radius.control, style: .continuous))
                }
                .buttonStyle(.plain)
                .disabled(connection.state != .connected || !connection.briefsSupported)
            }

            Text(brief.text)
                .font(.body.weight(.medium))
                .foregroundStyle(Theme.textPrimary)
                .fixedSize(horizontal: false, vertical: true)
                .textSelection(.enabled)
        }
    }

    private var editorBody: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack(spacing: 8) {
                Text(brief == nil ? "What's the goal?" : "Edit goal")
                    .font(.headline)
                    .foregroundStyle(Theme.textPrimary)
                Spacer(minLength: 8)
                if let brief {
                    Text("rev \(brief.rev) → \(brief.rev + 1)")
                        .font(.caption.monospacedDigit())
                        .foregroundStyle(Theme.textSecondary)
                }
            }

            TextField("Write the goal in your own words…", text: $draft, axis: .vertical)
                .textFieldStyle(.plain)
                .font(.body)
                .foregroundStyle(Theme.textPrimary)
                .lineLimit(3...10)
                .focused($focused)
                .padding(.horizontal, 12)
                .padding(.vertical, 10)
                .background(Theme.bubble, in: RoundedRectangle(cornerRadius: 12, style: .continuous))

            HStack(spacing: 10) {
                Text(sendHint)
                    .font(.caption)
                    .foregroundStyle(Theme.textSecondary)
                    .lineLimit(2)
                Spacer(minLength: 8)
                if brief != nil {
                    Button("Cancel", action: cancelEdit)
                        .font(.subheadline)
                        .buttonStyle(.bordered)
                        .controlSize(.small)
                }
                Button("Save", action: save)
                    .font(.subheadline.weight(.semibold))
                    .buttonStyle(.borderedProminent)
                    .tint(Theme.solid)
                    .foregroundStyle(Theme.onSolid)
                    .controlSize(.small)
                    .disabled(!canSave)
                    .keyboardShortcut(.return, modifiers: .command)
            }
        }
    }
}

/// One signed row for a participating agent: identity, status, rev badge,
/// staleness flag, activity/latest answer, inline reply box, and Open chat.
private struct BriefMemberRow: View {
    @Environment(DaemonConnection.self) private var connection
    let member: SessionSummary
    let timeline: SessionTimeline?
    let brief: Brief?
    let isHelper: Bool
    let open: () -> Void

    @State private var reply = ""
    @State private var expanded = false
    @State private var replyID: UUID?
    @State private var pickedStepsFor: String? = nil
    @State private var chosenStep: String? = nil

    private var replyStatus: BriefReplyStatus? {
        guard let replyID else { return nil }
        let pending = timeline?.pending.first { $0.id == replyID }
        return BriefReplyStatus(pending: pending)
    }

    private var canSend: Bool {
        member.acceptsPrompts
            && !reply.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
    }

    private func send() {
        let trimmed = reply.trimmingCharacters(in: .whitespacesAndNewlines)
        guard member.acceptsPrompts, !trimmed.isEmpty else { return }
        if sendReply(trimmed) {
            reply = ""
        }
    }

    @discardableResult
    private func sendReply(_ text: String) -> Bool {
        guard let id = connection.sendTrackedPrompt(session: member.id, text: text) else { return false }
        withAnimation(.snappy(duration: 0.2)) { replyID = id }
        return true
    }

    var body: some View {
        let tint = Theme.color(for: member.agent)
        let latestAnswer = timeline?.latestNonemptyReply
        let state = BriefModel.revState(brief: brief, member: member, hasAnswer: latestAnswer != nil)
        let replyStatus = replyStatus

        VStack(alignment: .leading, spacing: Theme.Spacing.md) {
            header(tint: tint, state: state)

            if let note = state.note {
                staleBanner(note: note, isStale: state.isStale)
            }

            if let brief, let previous = state.previousRevision {
                BriefChangesView(previous: brief.adoption?.previousText[String(previous)], current: brief.text)
                    .equatable()
            }

            answerBody(latestAnswer, showingReplyStatus: replyStatus != nil)

            if member.acceptsPrompts {
                replyBar(replyStatus)
            }
        }
        .padding(Theme.Spacing.lg)
        .frame(maxWidth: .infinity, alignment: .leading)
        .styrmanCard(accentBar: state.isStale ? Theme.attention : (member.status == .error ? Theme.error : nil))
    }

    private func header(tint: Color, state: BriefRevState) -> some View {
        HStack(alignment: .top, spacing: Theme.Spacing.md) {
            AgentSquareAvatar(agent: member.agent, size: 36, radius: 10)

            VStack(alignment: .leading, spacing: 4) {
                HStack(spacing: 6) {
                    Text(memberLabel(member))
                        .font(.headline.weight(.semibold))
                        .foregroundStyle(Theme.textPrimary)
                        .lineLimit(1)
                    if isHelper {
                        HelperTag()
                    }
                    Spacer(minLength: 4)
                    Button(action: open) {
                        Text("Open")
                            .font(.caption.weight(.semibold))
                            .foregroundStyle(Theme.textPrimary)
                            .padding(.horizontal, 10).padding(.vertical, 5)
                            .background(Theme.bubble, in: RoundedRectangle(cornerRadius: Theme.Radius.control, style: .continuous))
                    }
                    .buttonStyle(.plain)
                }

                HStack(spacing: 6) {
                    SessionStatusPill(
                        status: member.status,
                        agent: member.agent,
                        activity: member.activity,
                        resting: member.isResting
                    )
                    if let badge = state.badgeText {
                        Text(badge)
                            .font(.caption2.weight(.semibold).monospacedDigit())
                            .foregroundStyle(state.isStale ? Theme.attention : Theme.textSecondary)
                            .padding(.horizontal, 7)
                            .padding(.vertical, 3)
                            .background(
                                state.isStale ? Theme.attention.opacity(0.14) : Theme.bubble,
                                in: Capsule()
                            )
                            .lineLimit(1)
                    }
                }
            }
        }
    }

    @ViewBuilder
    private func statusView(tint: Color) -> some View {
        if member.status == .working {
            HStack(spacing: 3) {
                WorkingHelm(color: tint)
                Text(Theme.label(for: .working))
                    .font(.caption.weight(.medium))
                    .foregroundStyle(Theme.textSecondary)
            }
        } else {
            Text(Theme.label(for: member.status))
                .font(.caption.weight(.medium))
                .foregroundStyle(Theme.color(for: member.status))
                .lineLimit(1)
        }
    }

    private func staleBanner(note: String, isStale: Bool) -> some View {
        HStack(spacing: 6) {
            Image(systemName: isStale ? "exclamationmark.circle" : "clock")
                .font(.caption.weight(.semibold))
            Text(note)
                .font(.footnote)
                .fixedSize(horizontal: false, vertical: true)
        }
        .foregroundStyle(Theme.attention)
        .padding(.horizontal, 10)
        .padding(.vertical, 6)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(Theme.attention.opacity(0.10), in: RoundedRectangle(cornerRadius: 10, style: .continuous))
    }

    private func workingLine(tint: Color) -> some View {
        let activity = member.activity?.trimmingCharacters(in: .whitespacesAndNewlines)
        let line = (activity?.isEmpty == false) ? activity! : Seaway.label(nil)
        return HStack(spacing: 6) {
            WorkingHelm(color: tint)
            Text(line)
                .font(.footnote)
                .foregroundStyle(Theme.textSecondary)
                .lineLimit(1)
        }
    }

    @ViewBuilder
    private func answerBody(_ answer: String?, showingReplyStatus: Bool) -> some View {
        if let text = answer {
            let parsed = NextSteps.split(text)
            let bodyText = (!parsed.steps.isEmpty && !parsed.body.isEmpty) ? parsed.body : text
            let needsMore = bodyText.count > 320 || bodyText.components(separatedBy: .newlines).count > 7
            let showSteps = !parsed.steps.isEmpty
                && member.acceptsPrompts
                && member.status != .working
                && pickedStepsFor != text
                && !showingReplyStatus
            let shown = NextSteps.shownText(raw: text, buttonsShown: showSteps, chosen: chosenStep)
            VStack(alignment: .leading, spacing: 8) {
                if let shown {
                    ReplyText(raw: shown, selectable: true)
                        .lineLimit(expanded ? nil : 8)
                        .frame(maxHeight: expanded ? nil : 210, alignment: .top)
                        .clipped()
                }
                if needsMore {
                    Button(expanded ? "Less" : "More") {
                        withAnimation(.snappy(duration: 0.2)) { expanded.toggle() }
                    }
                    .font(.footnote.weight(.medium))
                    .foregroundStyle(Theme.textSecondary)
                    .buttonStyle(.plain)
                }
                if showSteps {
                    NextStepsBar(steps: parsed.steps, agent: member.agent) { step in
                        if sendReply(step) {
                            withAnimation(.snappy(duration: 0.2)) {
                                pickedStepsFor = text
                                chosenStep = step
                            }
                        }
                    }
                    .padding(.top, 2)
                    .transition(.opacity)
                }
            }
        } else if member.status != .working {
            Text(answerPlaceholder)
                .font(.callout)
                .foregroundStyle(Theme.textSecondary)
        }
    }

    private var answerPlaceholder: String {
        if timeline?.historyBefore != nil { return "Earlier history hasn’t loaded" }
        if connection.state == .connected, timeline?.isLive != true { return "Loading answer…" }
        return "No answer yet"
    }

    private func replyBar(_ replyStatus: BriefReplyStatus?) -> some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack(spacing: 8) {
                QuickPromptButton(disabled: !member.acceptsPrompts) { prompt in
                    sendReply(prompt)
                }
                if let replyStatus {
                    Label(replyStatus.label, systemImage: replyStatus.icon)
                        .font(.footnote.weight(.medium))
                        .foregroundStyle(replyStatus.sent ? Theme.live : Theme.attention)
                        .transition(.opacity)
                }
            }
            HStack(alignment: .bottom, spacing: 8) {
                MessageField(placeholder: "Reply to \(member.agent.displayName)…", text: $reply,
                             lines: 1...5, style: .callout, onReturn: send)
                    .padding(.horizontal, Theme.Spacing.md)
                    .padding(.vertical, 9)
                    .background(Theme.bubble, in: RoundedRectangle(cornerRadius: Theme.Radius.composer, style: .continuous))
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

private struct BriefChangesView: View, Equatable {
    let previous: String?
    let current: String

    var body: some View {
        if let previous {
            if let diff = BriefDiff.preview(from: previous, to: current) {
                Text(diff)
                    .font(.caption.monospaced())
                    .foregroundStyle(Theme.textSecondary)
                    .fixedSize(horizontal: false, vertical: true)
                    .textSelection(.enabled)
            }
        } else {
            Text("Earlier revision text unavailable")
                .font(.caption)
                .foregroundStyle(Theme.textSecondary)
        }
    }
}

struct BriefReplyStatus {
    let label: String
    let icon: String
    let sent: Bool

    init?(pending: SessionTimeline.PendingPrompt?) {
        guard let pending else { return nil }
        sent = pending.delivered && pending.failed == nil && !pending.outbox
            && !pending.recallRefused && pending.reviewBatch == nil
        label = sent ? "Sent" : pending.statusLabel
        if sent { icon = "checkmark.circle.fill" }
        else if pending.failed != nil || pending.unconfirmed || pending.recallRefused { icon = "exclamationmark.circle" }
        else { icon = "clock" }
    }
}

private struct HelperTag: View {
    var body: some View {
        Text("helper")
            .font(.caption2.weight(.medium))
            .foregroundStyle(Theme.textSecondary)
            .padding(.horizontal, 6)
            .padding(.vertical, 2)
            .background(Theme.bubble, in: Capsule())
    }
}

private func memberLabel(_ session: SessionSummary) -> String {
    if let name = session.name, !name.isEmpty {
        return "\(session.agent.displayName) · \(name)"
    }
    return session.agent.displayName
}
