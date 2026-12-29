import AppKit
import SwiftUI

/// Native macOS conversation view: readable replies (respecting ReplyFont),
/// folded tool steps (TextRow), approval cards with Allow ⌘⏎ / Deny ⌘⌫ / More,
/// helper approvals on the lead, latest in-between remark, and native AppKit composer.
struct MacConversationView: View {
    @Environment(Machines.self) private var machines
    @Environment(DaemonConnection.self) private var connection
    @Environment(MacAppState.self) private var appState
    @Environment(\.openInFamily) private var openInFamily
    let sessionId: String

    @AppStorage(TextFirst.key) private var textFirst = TextFirst.defaultOn
    @AppStorage(ConversationStyle.key) private var conversationStyle = ConversationStyle.defaultValue
    @AppStorage(TerminalLook.sizeKey) private var terminalSize = TerminalLook.Size.standard
    private var terminalLook: Bool { conversationStyle == .terminal }
    @State private var shown = 40
    @State private var atBottom = true
    @State private var watchedTarget: (id: String, connection: DaemonConnection)?
    @State private var selectedWorkItems: MacWorkPopoverPayload?
    @State private var demoDrafts = ComposerDrafts(defaults: nil)
    @State private var recallEditorID = UUID()
    @State private var mentioned: URL?
    @State private var openingMention: String?
    private var drafts: ComposerDrafts { connection.isDemo ? demoDrafts : .standard }

    private var timeline: SessionTimeline { connection.timeline(for: sessionId) }
    private var summary: SessionSummary? { connection.session(sessionId) }
    private var agent: AgentKind { summary?.agent ?? .unknown }

    private func agentTarget(_ direction: Int) -> String? {
        // Order only (see SessionDetailView.agentTarget).
        let crew = CrewGraph.build(for: sessionId, in: connection.sessions, timelineFor: { _ in nil })
        return AgentNavigation.target(from: sessionId, direction: direction, sessions: connection.sessions,
                                      position: { crew?.position(of: $0) })
    }

    private func agentAction(_ direction: Int) -> (() -> Void)? {
        guard let target = agentTarget(direction) else { return nil }
        return { if let openInFamily { openInFamily(target) } else { appState.selection = .session(target) } }
    }

    private var helperAsking: (SessionSummary, PermissionItem)? {
        guard summary?.helperOf == nil else { return nil }
        let helpers = connection.sessions.filter { $0.helperOf == sessionId && $0.status == .needsApproval }
        guard let h = helpers.max(by: { $0.updatedMs < $1.updatedMs }) else { return nil }
        let tl = connection.timeline(for: h.id)
        guard tl.isLive, let perm = tl.openPermissions.last else { return nil }
        return (h, perm)
    }

    var body: some View {
        let tl = timeline
        let sum = summary
        let theme = Theme.selected
        let codeAgentTint = theme.isCode ? sum.map { Theme.color(for: $0.agent) } : nil
        let busy = sum?.status == .working || sum?.status == .needsApproval
        let quoteDrafts = sum?.acceptsPrompts != false && sum?.status != .done ? drafts : nil
        let history = tl.conversationHistory
        let textRows = textFirst && !terminalLook ? timeline.textRows(working: busy) : nil
        let displayRows: [DisplayRow] = textRows == nil ? history.rows : []
        let totalCount = textRows?.count ?? displayRows.count

        VStack(spacing: 0) {
            if let substitution = sum?.size?.substitution {
                Label(substitution, systemImage: "arrow.triangle.swap")
                    .font(.subheadline)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .padding(12)
                    .background(.bar)
            }
            if let title = sum?.formTitle {
                SessionFormBanner(title: title, session: sessionId, connection: connection)
            }
            if let sum, sum.longSession != nil {
                LongSessionBanner(summary: sum, connection: connection) { target in
                    if let openInFamily { openInFamily(target) }
                    else { appState.selection = .session(target) }
                }
            }
            if let answer = sum?.leadAnswer {
                LeadAnswerRow(session: sessionId, answer: answer, connection: connection)
            }
            WorkStrip(session: sessionId, work: connection.work(for: sessionId), connection: connection) { target in
                if let openInFamily { openInFamily(target) }
                else { appState.selection = .session(target) }
            }
            // Goal brief strip if active
            if let brief = connection.briefs[briefLead], !brief.text.isEmpty {
                Button {
                    appState.showBrief = true
                } label: {
                    HStack(spacing: 6) {
                        Image(systemName: "scope")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                        Text(brief.text.split(separator: "\n").first.map(String.init) ?? brief.text)
                            .font(.caption)
                            .foregroundStyle(.secondary)
                            .lineLimit(1)
                            .truncationMode(.tail)
                        Spacer()
                        Text("rev \(brief.rev)")
                            .font(.caption2)
                            .foregroundStyle(.tertiary)
                    }
                    .padding(.horizontal, 16)
                    .padding(.vertical, 6)
                    .background(.bar)
                }
                .buttonStyle(.plain)
                Divider()
            }

            // Conversation scroll area
            ScrollViewReader { proxy in
                ScrollView {
                    LazyVStack(alignment: .leading, spacing: terminalLook ? 5 : 12) {
                        HistoryIncompleteHint(timeline: tl)
                        if totalCount > shown {
                            HStack {
                                Spacer()
                                Button("Show earlier messages") { shown += 25 }
                                    .buttonStyle(.borderless)
                                    .controlSize(.small)
                                Spacer()
                            }
                            .padding(.top, 4)
                        }

                        if let textRows {
                            let lastWork = textRows.last { if case .work = $0 { true } else { false } }?.id
                            ForEach(textRows.suffix(shown)) { row in
                                switch row {
                                case .item(let item):
                                    MacTimelineRow(item: item, cwd: sum?.cwd, sessionId: sessionId, agent: agent,
                                                    role: sum?.role, quoteDrafts: quoteDrafts,
                                                    liveReply: history.liveReply.flatMap { $0.id == item.id ? $0 : nil })
                                        .id(item.id)
                                case .work(let id, let items):
                                    MacWorkFoldRow(
                                        items: items,
                                        cwd: sum?.cwd,
                                        duration: TextRow.turnDuration(for: id, in: textRows),
                                        running: sum?.status == .working && id == lastWork
                                    ) {
                                        selectedWorkItems = MacWorkPopoverPayload(
                                            title: MacWorkFoldRow.summaryLabel(items, cwd: sum?.cwd, duration: TextRow.turnDuration(for: id, in: textRows)),
                                            items: items,
                                            cwd: sum?.cwd
                                        )
                                    }
                                    .id(id)
                                }
                            }
                        } else {
                            ForEach(displayRows.suffix(shown)) { row in
                                switch row {
                                case .item(let item):
                                    MacTimelineRow(item: item, cwd: sum?.cwd, sessionId: sessionId, agent: agent,
                                                    role: sum?.role, quoteDrafts: quoteDrafts,
                                                    liveReply: history.liveReply.flatMap { $0.id == item.id ? $0 : nil })
                                        .id(item.id)
                                case .tools(let id, let tools) where terminalLook:
                                    LazyVStack(alignment: .leading, spacing: 4) {
                                        ForEach(tools, id: \.call) { TerminalToolRow(item: $0, cwd: sum?.cwd, agent: agent) }
                                    }.id(id)
                                case .tools(let id, let tools):
                                    MacWorkFoldRow(
                                        items: tools.map { .tool(id: $0.call, $0) },
                                        cwd: sum?.cwd,
                                        duration: nil,
                                        running: false
                                    ) {
                                        selectedWorkItems = MacWorkPopoverPayload(
                                            title: "\(tools.count) \(tools.count == 1 ? "step" : "steps")",
                                            items: tools.map { .tool(id: $0.call, $0) },
                                            cwd: sum?.cwd
                                        )
                                    }
                                    .id(id)
                                }
                            }
                        }

                        ForEach(tl.pending) { p in
                            if terminalLook {
                                VStack(alignment: .leading, spacing: 4) {
                                    TerminalUserRow(text: p.text, files: nil, fromPhone: false, agent: agent).opacity(0.7)
                                    pendingPromptStatus(p, alignment: .leading)
                                }
                            } else {
                                HStack {
                                    Spacer(minLength: 60)
                                    VStack(alignment: .trailing, spacing: 4) {
                                        Text(Theme.selected.promptPrefix + p.text)
                                            .font(.body)
                                            .foregroundColor(Theme.selected.isCode ? Theme.ownMessage : nil)
                                            .padding(.horizontal, 12)
                                            .padding(.vertical, 8)
                                            .background(Theme.bubble, in: RoundedRectangle(cornerRadius: Theme.selected.radius(10), style: .continuous))
                                            .codeOutline()
                                        pendingPromptStatus(p, alignment: .trailing)
                                    }
                                }
                            }
                        }

                        // Working indicator (in-between remarks stay in their own rows)
                        if sum?.status == .working && terminalLook {
                            TerminalCursor(agent: agent)
                        } else if sum?.status == .working {
                            HStack(alignment: .top, spacing: 8) {
                                ProgressView()
                                    .controlSize(.small)
                                VStack(alignment: .leading, spacing: 4) {
                                    MacActivityLine(timeline: tl, cwd: sum?.cwd, fallback: sum?.activity)
                                }
                            }
                            .padding(.vertical, 4)
                        }

                        if tl.isLive && !tl.hasContent && tl.pending.isEmpty && history.liveReply == nil {
                            ContentUnavailableView(
                                "Nothing yet",
                                systemImage: "ellipsis.bubble",
                                description: Text("Prompts, tool calls, and replies appear here as they happen.")
                            )
                            .padding(.top, 40)
                        }

                        Color.clear.frame(height: 1).id("bottom")
                    }
                    .padding(.horizontal, 20)
                    .padding(.vertical, 16)
                    .frame(maxWidth: terminalLook ? .infinity : 820, alignment: .leading)
                    .frame(maxWidth: .infinity)
                }
                .environment(\.codeAgentTint, codeAgentTint)
                .onChange(of: sessionId) { _, _ in
                    shown = 40
                    proxy.scrollTo("bottom", anchor: .bottom)
                }
                .onChange(of: tl.pending.count) { old, new in
                    if new > old {
                        withAnimation(.easeOut(duration: 0.2)) {
                            proxy.scrollTo("bottom", anchor: .bottom)
                        }
                    }
                }
            }

            // Helper / lead chips bar (using openInFamily / HelperNavigation.go)
            if let sum {
                let asker = sum.helperOf.flatMap { connection.session($0) }
                let helpers = connection.sessions
                    .filter { $0.helperOf == sessionId }
                    .sorted { $0.createdMs < $1.createdMs }
                if asker != nil || !helpers.isEmpty {
                    Divider()
                    ScrollView(.horizontal, showsIndicators: false) {
                        HStack(spacing: 8) {
                            if let asker {
                                macFamilyChip(
                                    session: asker,
                                    title: "Back to \(asker.name ?? asker.repoName)"
                                )
                            }
                            ForEach(helpers) { helper in
                                macFamilyChip(
                                    session: helper,
                                    title: "\(helper.agent.displayName): \(helper.name ?? helper.repoName)"
                                )
                            }
                        }
                        .padding(.horizontal, 16)
                        .padding(.vertical, 6)
                    }
                    .background(.bar)
                }
            }

            // Open approval(s) pinned above composer (session's own, or a helper's on the lead)
            if !terminalLook, let perm = tl.openPermissions.last {
                Divider()
                MacApprovalCard(
                    item: perm,
                    sessionId: sessionId,
                    cwd: sum?.cwd,
                    helperBanner: nil
                )
                .padding(.horizontal, 20)
                .padding(.vertical, 10)
                .frame(maxWidth: terminalLook ? .infinity : 820)
                .frame(maxWidth: .infinity)
                .background(.background)
            } else if tl.openPermissions.isEmpty, let (helper, perm) = helperAsking {
                Divider()
                MacApprovalCard(
                    item: perm,
                    sessionId: helper.id,
                    cwd: helper.cwd,
                    helperBanner: helper
                )
                .padding(.horizontal, 20)
                .padding(.vertical, 10)
                .frame(maxWidth: terminalLook ? .infinity : 820)
                .frame(maxWidth: .infinity)
                .background(.background)
            }

            Divider()

            // Native Mac composer
            if sum?.acceptsPrompts != false {
                MacComposerView(
                    sessionId: sessionId,
                    agent: agent,
                    status: sum?.status ?? .unknown,
                    canStop: (sum?.status == .working || sum?.status == .needsApproval) && sum?.hasLiveControls == true,
                    drafts: drafts, recallEditorID: recallEditorID,
                    previousAgent: agentAction(-1), nextAgent: agentAction(1),
                    agentTargets: [agentTarget(-1) ?? "", agentTarget(1) ?? ""]
                )
                .id(sessionId)
            } else {
                HStack {
                    Image(systemName: "eye")
                        .foregroundStyle(.secondary)
                    Text("Read-only session — prompts can only be sent from its terminal.")
                        .font(.callout)
                        .foregroundStyle(.secondary)
                    Spacer()
                }
                .padding(.horizontal, 16)
                .padding(.vertical, 10)
                .background(.bar)
                .agentKeyboardCommands(key: [sessionId, agentTarget(-1) ?? "", agentTarget(1) ?? ""]) {
                    AgentKeyboardCommands(plain: false, previous: agentAction(-1), next: agentAction(1))
                }
            }
        }
        .background(terminalLook || theme.isCode
                    ? Theme.agentHint(Theme.canvas, codeAgentTint, by: Theme.codeConversationTint)
                    : Color(nsColor: .textBackgroundColor))
        .environment(\.openURL, OpenURLAction { url in
            guard let path = FilePreviewRoute.mentionedPath(for: url) else { return .systemAction }
            if openingMention == nil { openingMention = path }
            return .handled
        })
        .modifier(DocumentFilePreview(file: $mentioned))
        .task(id: openingMention) {
            guard let path = openingMention else { return }
            defer { if !Task.isCancelled { openingMention = nil } }
            do {
                let file = try await connection.mentionedFile(session: sessionId, path: path)
                if !Task.isCancelled { mentioned = file }
            } catch {
                if !Task.isCancelled {
                    connection.lastError = "Couldn't open \(path): \(error.localizedDescription)"
                }
            }
        }
        .environment(\.terminalLook, terminalLook)
        .environment(\.terminalFont, terminalSize.font)
        .environment(\.terminalTextSize, terminalSize)
        .onAppear { syncWatch() }
        .onChange(of: sessionId) { _, _ in
            openingMention = nil
            mentioned = nil
            syncWatch()
        }
        .onDisappear {
            if let prev = watchedTarget {
                prev.connection.unwatch(prev.id)
                watchedTarget = nil
            }
        }
        .waitingSheet(item: $selectedWorkItems) { payload in
            MacWorkDetailSheet(payload: payload)
        }
    }

    private var briefLead: String {
        connection.sessions.first { $0.id == sessionId }?.helperOf ?? sessionId
    }

    private func macFamilyChip(session: SessionSummary, title: String) -> some View {
        Button {
            if let openInFamily {
                openInFamily(session.id)
            } else {
                appState.openInFamily(session.id)
            }
        } label: {
            HStack(spacing: 6) {
                AgentSquareAvatar(agent: session.agent, size: 16, radius: 4)
                Text(title)
                    .font(.caption.weight(.medium))
                    .lineLimit(1)
                Circle()
                    .fill(MacHelpers.statusDotColor(session.status))
                    .frame(width: 6, height: 6)
            }
            .padding(.horizontal, 8)
            .padding(.vertical, 4)
            .background(Theme.surface, in: Capsule())
            .overlay(Capsule().strokeBorder(Theme.selected.isCode ? Theme.border : Color(nsColor: .separatorColor), lineWidth: 1))
        }
        .buttonStyle(.plain)
    }

    private func pendingPromptStatus(_ prompt: SessionTimeline.PendingPrompt, alignment: HorizontalAlignment) -> some View {
        VStack(alignment: alignment, spacing: 4) {
            Text(prompt.statusLabel).font(.caption2).foregroundStyle(.secondary)
            if prompt.recallRefused {
                RecallCopyActions(text: prompt.text) { connection.dismissPending(session: sessionId, prompt.id) }
            } else if let reason = prompt.recallFailure {
                Text(reason).font(.caption2).foregroundStyle(Theme.attention)
            }
            if connection.state == .connected && connection.promptRecallSupported && timeline.isLive && prompt.canRecall {
                Button("Recall") { connection.recallPrompt(session: sessionId, prompt.id, editorID: recallEditorID) }
                    .controlSize(.small)
                    .disabled(prompt.recalling)
            }
            if prompt.outbox {
                Button("Dismiss") { connection.dismissPending(session: sessionId, prompt.id) }
                    .controlSize(.small)
            }
        }
    }

    private func syncWatch() {
        if let prev = watchedTarget, prev.id != sessionId || prev.connection !== connection {
            prev.connection.unwatch(prev.id)
            watchedTarget = nil
        }
        if watchedTarget == nil {
            connection.watch(sessionId)
            watchedTarget = (sessionId, connection)
        }
    }
}

/// One timeline item rendered with native macOS typography and selection.
private struct MacTimelineRow: View {
    let item: TimelineItem
    let cwd: String?
    let sessionId: String
    let agent: AgentKind
    let role: String?
    let quoteDrafts: ComposerDrafts?
    var liveReply: SessionTimeline.LiveReply? = nil
    @Environment(\.colorScheme) private var scheme
    @Environment(\.terminalLook) private var terminal
    @Environment(\.codeAgentTint) private var codeAgentTint

    private func replyText(_ text: String) -> some View {
        ReplyText(raw: text, selectable: true, codeAgentTint: codeAgentTint,
                  onQuote: quoteDrafts.map { drafts in
                      { drafts.stageQuote($0, for: sessionId) }
                  })
    }

    var body: some View {
        if let presentation = LeadPlaybookPresentation(item: item, role: role) {
            LeadPlaybookRow(presentation: presentation, content: row)
        } else {
            row(item)
        }
    }

    @ViewBuilder
    private func row(_ item: TimelineItem) -> some View {
        switch item {
        case .user(_, let text, let fromPhone, let at, let readAt) where terminal:
            VStack(alignment: .leading, spacing: 3) {
                TerminalTurn(at: at)
                TerminalUserRow(text: text, files: nil, fromPhone: fromPhone, agent: agent)
                if let readAt { PromptReadReceipt(at: readAt) }
            }
        case .tool(_, let t) where terminal:
            TerminalToolRow(item: t, cwd: cwd, agent: agent)
        case .assistant(_, let text, _) where terminal:
            replyText(liveReply?.text ?? text)
        case .permission(_, let p) where terminal && p.isQuestion:
            QuestionCard(item: p, sessionId: sessionId)
        case .permission(_, let p) where terminal && p.isOpen:
            MacApprovalCard(item: p, sessionId: sessionId, cwd: cwd, helperBanner: nil)
                .id(p.request)
        case .user(_, let text, _, _, let readAt):
            HStack {
                Spacer(minLength: 60)
                VStack(alignment: .trailing, spacing: 4) {
                    Group {
                        if ReviewMessage.isReview(text) {
                            ReplyText(raw: text, selectable: true, ownPrompt: true)
                        } else {
                            Text(Theme.selected.promptPrefix + text).font(.body).textSelection(.enabled)
                                .foregroundColor(Theme.selected.isCode ? Theme.ownMessage : nil)
                        }
                    }
                    .padding(.horizontal, 12)
                    .padding(.vertical, 8)
                    .background(Theme.bubble, in: RoundedRectangle(cornerRadius: Theme.selected.radius(10), style: .continuous))
                    .codeOutline()
                    if let readAt { PromptReadReceipt(at: readAt) }
                }
            }

        case .assistant(_, let text, _):
            VStack(alignment: .leading, spacing: 6) {
                replyText(liveReply?.text ?? text)
                if liveReply == nil {
                    HStack(spacing: 8) {
                        Button {
                            NSPasteboard.general.clearContents()
                            NSPasteboard.general.setString(text, forType: .string)
                        } label: {
                            Label("Copy", systemImage: "doc.on.doc")
                                .labelStyle(.iconOnly)
                                .font(.caption)
                        }
                        .buttonStyle(.borderless)
                        .foregroundStyle(.secondary)
                        .help("Copy reply")
                    }
                }
            }
            .frame(maxWidth: .infinity, alignment: .leading)

        case .reasoning(_, let notes):
            ReasoningRow(notes: notes).equatable()

        case .notice(_, let text, let warning, _):
            HStack(spacing: 6) {
                Image(systemName: warning ? "exclamationmark.triangle" : "info.circle")
                    .font(.caption)
                    .foregroundStyle(warning ? Theme.attention : .secondary)
                Text(text)
                    .font(.callout)
                    .foregroundStyle(warning ? Theme.attention : .secondary)
                    .textSelection(.enabled)
            }
            .padding(.vertical, 2)

        case .permission(_, let p):
            if !p.isOpen, let text = p.resolutionText {
                HStack(spacing: 6) {
                    Image(systemName: "checkmark.shield")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                    Text("\(MacHelpers.displayTitle(p.tool, cwd: cwd)) — \(text)")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .lineLimit(1)
                }
            }

        case .checks(_, let brief):
            ChecksRow(brief: brief, sessionId: sessionId)

        case .goalReport(_, let card):
            GoalReportCard(item: card, sessionId: sessionId, agent: agent)

        case .tool(_, let t):
            HStack(spacing: 6) {
                Image(systemName: Theme.symbol(for: t.tool.kind))
                    .font(.caption)
                    .foregroundStyle(.secondary)
                Text(MacHelpers.displayTitle(t.tool, cwd: cwd))
                    .font(.system(.caption, design: .monospaced))
                    .foregroundStyle(.secondary)
                    .lineLimit(1)
            }

        default:
            EmptyView()
        }
    }
}

/// Compact folded tool-steps bar reusing TextRow's grouping.
private struct MacWorkFoldRow: View {
    let items: [TimelineItem]
    let cwd: String?
    let duration: TimeInterval?
    let running: Bool
    let action: () -> Void

    static func summaryLabel(_ items: [TimelineItem], cwd: String?, duration: TimeInterval?) -> String {
        let tools = items.compactMap { if case .tool(_, let t) = $0 { t } else { nil } }
        var parts: [String] = []
        if !tools.isEmpty {
            parts.append("\(tools.count) \(tools.count == 1 ? "step" : "steps")")
        }
        let edits = tools.filter { $0.tool.kind == .edit }.count
        if edits > 0 {
            parts.append("\(edits) \(edits == 1 ? "edit" : "edits")")
        }
        if let duration, duration >= 1 {
            parts.append("\(Int(duration.rounded()))s")
        }
        return parts.isEmpty ? "Activity" : parts.joined(separator: " · ")
    }

    var body: some View {
        Button(action: action) {
            HStack(spacing: 6) {
                if running {
                    ProgressView().controlSize(.mini)
                } else {
                    Image(systemName: "wrench.and.screwdriver")
                        .font(.caption2)
                        .foregroundStyle(.secondary)
                }
                Text(Self.summaryLabel(items, cwd: cwd, duration: duration))
                    .font(.caption)
                    .foregroundStyle(.secondary)
                Image(systemName: "chevron.right")
                    .font(.caption2)
                    .foregroundStyle(.tertiary)
            }
            .padding(.horizontal, 8)
            .padding(.vertical, 4)
            .background(.quaternary.opacity(0.5), in: RoundedRectangle(cornerRadius: 6, style: .continuous))
        }
        .buttonStyle(.plain)
    }
}

private struct MacWorkPopoverPayload: Identifiable {
    let id = UUID()
    let title: String
    let items: [TimelineItem]
    let cwd: String?
}

private struct MacWorkDetailSheet: View {
    let payload: MacWorkPopoverPayload
    @Environment(\.dismiss) private var dismiss

    var body: some View {
        VStack(spacing: 0) {
            HStack {
                Text(payload.title)
                    .font(.headline)
                Spacer()
                Button("Done") { dismiss() }
                    .keyboardShortcut(.cancelAction)
            }
            .padding()
            Divider()
            ScrollView {
                VStack(alignment: .leading, spacing: 10) {
                    ForEach(payload.items) { item in
                        switch item {
                        case .tool(_, let t):
                            VStack(alignment: .leading, spacing: 4) {
                                HStack(spacing: 6) {
                                    Image(systemName: Theme.symbol(for: t.tool.kind))
                                        .font(.caption)
                                        .foregroundStyle(.secondary)
                                    Text(MacHelpers.displayTitle(t.tool, cwd: payload.cwd))
                                        .font(.system(.callout, design: .monospaced))
                                        .textSelection(.enabled)
                                    Spacer()
                                }
                                if t.tool.kind == .edit, let diffs = FileDiff.from(t.tool) {
                                    DiffPreview(diffs: diffs, cwd: payload.cwd, maxLines: 24)
                                }
                            }
                            .padding(8)
                            .background(.quaternary.opacity(0.35), in: RoundedRectangle(cornerRadius: 8))
                        case .assistant(_, let text, _):
                            ReplyText(raw: text, selectable: true)
                                .padding(.vertical, 2)
                        default:
                            EmptyView()
                        }
                    }
                }
                .padding()
            }
        }
        .frame(minWidth: 520, idealWidth: 600, minHeight: 380, idealHeight: 480)
    }
}

/// Native macOS approval card with Allow ⌘⏎, Deny ⌘⌫, More menu, and optional workspace rule sheet.
struct MacApprovalCard: View {
    @Environment(\.terminalLook) private var terminal
    @Environment(\.terminalFont) private var terminalFont
    @State private var showTerminalDetails = false
    @FocusState private var terminalPromptFocused: Bool
    @Environment(DaemonConnection.self) private var connection
    let item: PermissionItem
    let sessionId: String
    let cwd: String?
    let helperBanner: SessionSummary?

    @State private var sent: String?
    @State private var showWorkspaceRule = false
    @State private var ruleSaved = false

    private var canAnswer: Bool {
        connection.state == .connected && connection.timeline(for: sessionId).isLive
    }

    var body: some View {
        card.reportsShown(item.isOpen ? item.request : nil, session: sessionId, on: connection)
            // Again once the Mac says it keeps answers (a card shown while reconnecting).
            .task(id: item.isOpen && connection.savedAnswersSupported ? item.request : nil) {
                if item.isOpen { connection.requestAlwaysOffer(session: sessionId, request: item.request) }
            }
    }

    @ViewBuilder
    private var card: some View {
        let title = MacHelpers.displayTitle(item.tool, cwd: cwd)
        let approverOnly = connection.isApproverOnlyForCurrentUser(tool: item.tool, cwd: cwd)
        if terminal && item.isQuestion {
            QuestionCard(item: item, sessionId: sessionId)
        } else if terminal {
            VStack(alignment: .leading, spacing: 5) {
                CommandComparisonLine(item: item)
                Text("? Allow: " + title)
                    .foregroundStyle(Theme.attention)
                    .textSelection(.enabled)
                if let helper = helperBanner {
                    Text("From " + helper.agent.displayName).foregroundStyle(Theme.textSecondary)
                }
                if approverOnly {
                    Text("Waiting for an approver").foregroundStyle(Theme.textSecondary)
                } else {
                    let approve = item.options.first { $0.kind == .allowOnce }
                    let deny = item.options.first { $0.kind == .rejectOnce }
                    HStack(spacing: 12) {
                        if let opt = approve {
                            Button(Theme.selected.approvalLabel(AppTheme.promptLabel("[y] approve"), allow: true)) { send(opt) }
                                .disabled(sent != nil || !canAnswer)
                        }
                        if let opt = deny {
                            Button(Theme.selected.approvalLabel(AppTheme.promptLabel("[n] deny"), allow: false)) { send(opt) }
                                .disabled(sent != nil || !canAnswer)
                        }
                        Button("[o] open") { showTerminalDetails = true }
                        if sent != nil { Text("Sending…") }
                    }
                    .buttonStyle(.plain)
                    .focusable()
                    .focused($terminalPromptFocused)
                    .onKeyPress("y") {
                        guard canAnswer, sent == nil, let approve else { return .ignored }
                        send(approve)
                        return .handled
                    }
                    .onKeyPress("n") {
                        guard canAnswer, sent == nil, let deny else { return .ignored }
                        send(deny)
                        return .handled
                    }
                    .onKeyPress("o") { showTerminalDetails = true; return .handled }
                }
            }
            .font(terminalFont)
            .frame(maxWidth: .infinity, alignment: .leading)
            .codeCard(title: "Allow this?")
            .sheet(isPresented: $showTerminalDetails) {
                VStack {
                    MacApprovalCard(item: item, sessionId: sessionId, cwd: cwd, helperBanner: helperBanner)
                        .environment(\.terminalLook, false)
                    Button("Done") { showTerminalDetails = false }
                }
                .padding()
                .frame(minWidth: 420)
            }
        } else { chatCard }
    }

    private func approvalTitle(_ option: PermissionOption) -> String {
        let title = MacHelpers.splitOptionLabel(option.label).head
        switch option.kind {
        case .allowOnce: return Theme.selected.approvalLabel(title, allow: true)
        case .rejectOnce: return Theme.selected.approvalLabel(title, allow: false)
        default: return title
        }
    }

    @ViewBuilder private var chatCard: some View {
        let title = MacHelpers.displayTitle(item.tool, cwd: cwd)
        let reason = item.tool.kind == .execute ? item.tool.input["description"]?.string : nil
        let approverOnly = connection.isApproverOnlyForCurrentUser(tool: item.tool, cwd: cwd)
        let ws = connection.workspace(for: cwd)
        let canSaveRule = !item.tool.isGoalReserveApproval && ws != nil && connection.canManageWorkspaceRules(for: cwd)
            && item.options.contains(where: { $0.kind.isAllow })
        let primaryOpt = item.options.first(where: { $0.kind == .allowOnce }) ?? item.options.first(where: { $0.kind.isAllow })
        let denyOpt = item.options.first(where: { $0.kind == .rejectOnce || $0.kind == .rejectAlways })
        let otherOpts = item.options.filter { $0.id != primaryOpt?.id && $0.id != denyOpt?.id }
        // "Always for this repo": the always-allow rule the Mac would make (personal mode).
        let repoRule: AlwaysRuleOffer? = item.tool.isGoalReserveApproval || !item.options.contains(where: { $0.kind == .allowOnce })
            ? nil : connection.alwaysOffer(for: item.request)?.rule

        VStack(alignment: .leading, spacing: 10) {
            if let helper = helperBanner {
                HStack(spacing: 6) {
                    AgentSquareAvatar(agent: helper.agent, size: 18, radius: 4)
                    Text("\(helper.agent.displayName) helper asks")
                        .font(.caption.weight(.semibold))
                        .foregroundStyle(Theme.attention)
                }
            }

            HStack(spacing: 6) {
                Image(systemName: "hand.raised.fill")
                    .foregroundStyle(Theme.attention)
                if !Theme.selected.isCode {
                    Text("Allow this?")
                        .font(.headline)
                }
                Spacer()
                if let deadline = item.expiresAt {
                    TimelineView(.periodic(from: .now, by: 1)) { ctx in
                        let rem = Int(deadline.timeIntervalSince(ctx.date))
                        if rem > 0 {
                            Text(rem >= 60 ? "\(rem / 60)m left" : "\(rem)s left")
                                .font(.caption)
                                .monospacedDigit()
                                .foregroundStyle(.secondary)
                        }
                    }
                }
            }

            CommandComparisonLine(item: item)
            Text(title)
                .font(item.tool.kind == .execute ? .system(.callout, design: .monospaced) : .callout)
                .textSelection(.enabled)
                .padding(8)
                .frame(maxWidth: .infinity, alignment: .leading)
                .background(Theme.codeFill, in: RoundedRectangle(cornerRadius: 6, style: .continuous))

            if let reason, !reason.isEmpty {
                Text(reason)
                    .font(.callout)
                    .foregroundStyle(.secondary)
            }

            if approverOnly {
                Label("Waiting for an approver", systemImage: "lock.shield")
                    .font(.callout)
                    .foregroundStyle(.secondary)
            } else {
                HStack(spacing: 8) {
                    if let denyOpt {
                        Button(role: .destructive) {
                            send(denyOpt)
                        } label: {
                            HStack(spacing: 4) {
                                Text(approvalTitle(denyOpt))
                                Text("⌘⌫").font(.caption2).foregroundStyle(.secondary)
                            }
                        }
                        .buttonStyle(.bordered)
                        .disabled(sent != nil || !canAnswer)
                    }

                    if !otherOpts.isEmpty || canSaveRule || repoRule != nil {
                        Menu("More") {
                            ForEach(otherOpts) { opt in
                                Button(opt.label) { send(opt) }
                                    .disabled(sent != nil || !canAnswer)
                            }
                            if let repoRule, let allow = item.options.first(where: { $0.kind == .allowOnce }) {
                                if !otherOpts.isEmpty { Divider() }
                                Button("Always for this repo") {
                                    send(allow, always: true)
                                }
                                .disabled(sent != nil || !canAnswer)
                            }
                            if let ws, canSaveRule {
                                if !otherOpts.isEmpty || repoRule != nil { Divider() }
                                Button("Always allow in \(ws.name)…") {
                                    showWorkspaceRule = true
                                }
                                .disabled(sent != nil || !canAnswer)
                            }
                        }
                        .menuStyle(.borderedButton)
                        .fixedSize()
                    }

                    Spacer()

                    if let primaryOpt {
                        Button {
                            send(primaryOpt)
                        } label: {
                            HStack(spacing: 4) {
                                Text(approvalTitle(primaryOpt))
                                Text("⌘⏎").font(.caption2).opacity(0.75)
                            }
                        }
                        .buttonStyle(.borderedProminent)
                        .disabled(sent != nil || !canAnswer)
                    }
                }
            }

            if ruleSaved {
                Text("Workspace rule requested · Waiting for an owner to approve")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
        }
        .padding(12)
        .background(
            RoundedRectangle(cornerRadius: Theme.selected.radius(10), style: .continuous)
                .fill(Theme.surface)
        )
        .overlay(
            RoundedRectangle(cornerRadius: Theme.selected.radius(10), style: .continuous)
                .strokeBorder(Theme.selected.isCode ? Theme.border : Theme.attention.opacity(0.45), lineWidth: 1)
        )
        .overlay(alignment: .topLeading) {
            if Theme.selected.isCode { CodeBorderTitle(title: "Allow this?") }
        }
        .waitingSheet(isPresented: $showWorkspaceRule) {
            if let ws {
                MacAlwaysAllowRuleSheet(
                    workspace: ws,
                    tool: item.tool,
                    command: ["command", "CommandLine", "Command"].compactMap { item.tool.input[$0]?.string }.first
                ) { toolKind, prefix in
                    if let allow = primaryOpt { send(allow) }
                    _ = try await connection.submitAdminRequest(.addWorkspaceRule(
                        workspace: ws.id,
                        toolKind: toolKind,
                        prefix: prefix,
                        level: .autoAllow,
                        allowShellChaining: false
                    ))
                    ruleSaved = true
                }
            }
        }
    }

    private func send(_ opt: PermissionOption, always: Bool = false) {
        if connection.resolvePermission(session: sessionId, request: item.request, option: opt.id,
                                        alwaysPicked: always ? [] : nil, failed: { sent = nil }) {
            sent = opt.id
        }
    }
}

/// Mac-native sheet to edit command prefix before saving an auto-allow workspace rule.
struct MacAlwaysAllowRuleSheet: View {
    let workspace: TeamWorkspace
    let tool: ToolInfo
    let command: String?
    let onSave: (String, String?) async throws -> Void

    @Environment(\.dismiss) private var dismiss
    @State private var prefix: String
    @State private var saving = false
    @State private var error: String?

    init(workspace: TeamWorkspace, tool: ToolInfo, command: String?, onSave: @escaping (String, String?) async throws -> Void) {
        self.workspace = workspace
        self.tool = tool
        self.command = command
        self.onSave = onSave
        let initial = tool.kind == .execute ? WorkspaceRuleHelper.suggestedPrefix(for: command ?? tool.title) : ""
        _prefix = State(initialValue: initial)
    }

    private var trimmed: String { prefix.trimmingCharacters(in: .whitespacesAndNewlines) }
    private var hasChaining: Bool { tool.kind == .execute && WorkspaceRuleHelper.hasShellChaining(trimmed) }
    private var canSave: Bool { !saving && !hasChaining && (tool.kind != .execute || !trimmed.isEmpty) }

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            Text("Always allow in \(workspace.name)")
                .font(.headline)
            Text(tool.kind == .execute ? "Command prefix to auto-allow:" : "Tool kind: \(tool.kind.rawValue)")
                .font(.callout)
                .foregroundStyle(.secondary)
            if tool.kind == .execute {
                TextField("e.g. cargo test", text: $prefix)
                    .textFieldStyle(.roundedBorder)
                    .font(.system(.body, design: .monospaced))
            }
            if hasChaining {
                Label("Remove shell chaining operators (;, &&, ||, |, `, $() from the prefix.", systemImage: "exclamationmark.triangle.fill")
                    .font(.caption)
                    .foregroundStyle(Theme.error)
            }
            if let error {
                Text(error).font(.caption).foregroundStyle(Theme.error)
            }
            HStack {
                Spacer()
                Button("Cancel") { dismiss() }
                    .keyboardShortcut(.cancelAction)
                Button("Allow & Save Rule") {
                    saving = true
                    error = nil
                    Task {
                        defer { saving = false }
                        do {
                            try await onSave(tool.kind.rawValue, trimmed.isEmpty ? nil : trimmed)
                            dismiss()
                        } catch {
                            self.error = error.localizedDescription
                        }
                    }
                }
                .buttonStyle(.borderedProminent)
                .disabled(!canSave)
                .keyboardShortcut(.defaultAction)
            }
        }
        .padding(20)
        .frame(width: 420)
    }
}

/// Native macOS composer: Return sends, Shift+Return inserts newline, ⌘V pastes images.
struct MacComposerView: View {
    @Environment(\.terminalLook) private var terminal
    @Environment(\.terminalFont) private var terminalFont
    @Environment(DaemonConnection.self) private var connection
    let sessionId: String
    let agent: AgentKind
    let status: SessionStatus
    let canStop: Bool
    let drafts: ComposerDrafts
    let recallEditorID: UUID
    var previousAgent: (() -> Void)? = nil
    var nextAgent: (() -> Void)? = nil
    /// Where the two go (empty for none); the keyboard commands follow these.
    var agentTargets: [String] = []
    @State private var text = ""
    @State private var inputFocused = false
    @State private var attachments: [MacPastedImage] = []
    @State private var sending = false

    private var quote: String? { drafts.quote(for: sessionId) }

    private var isEmpty: Bool {
        text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty && attachments.isEmpty && quote == nil
    }

    private var canSend: Bool { status != .done && !sending && !isEmpty }

    var body: some View {
        VStack(spacing: 6) {
            if let quote {
                QuotePreview(excerpt: quote) { drafts.removeQuote(for: sessionId) }
                    .padding(.horizontal, 16)
                    .padding(.top, 6)
            }
            if !attachments.isEmpty {
                ScrollView(.horizontal, showsIndicators: false) {
                    HStack(spacing: 8) {
                        ForEach(attachments) { item in
                            ZStack(alignment: .topTrailing) {
                                Image(nsImage: item.image)
                                    .resizable()
                                    .scaledToFill()
                                    .frame(width: 52, height: 52)
                                    .clipShape(RoundedRectangle(cornerRadius: 6))
                                Button {
                                    attachments.removeAll { $0.id == item.id }
                                } label: {
                                    Image(systemName: "xmark.circle.fill")
                                        .font(.caption)
                                        .foregroundStyle(.white, .black.opacity(0.7))
                                }
                                .buttonStyle(.plain)
                                .offset(x: 4, y: -4)
                            }
                        }
                    }
                    .padding(.horizontal, 16)
                    .padding(.top, 6)
                }
            }

            let lineCount = max(1, text.components(separatedBy: "\n").count)
            let composerHeight = min(max(36, CGFloat(lineCount) * 18 + 18), 110)
            HStack(alignment: .bottom, spacing: 10) {
                let theme = Theme.selected
                if terminal && !theme.isCode {
                    Text("❯").font(terminalFont)
                        .foregroundStyle(Theme.color(for: agent))
                        .padding(.bottom, 12)
                }
                let showsCursor = theme.isCode && status != .done && text.isEmpty && inputFocused
                let fieldFont = Font.system(size: NSFont.systemFontSize, design: .monospaced)
                HStack(alignment: .top, spacing: 4) {
                    if theme.isCode {
                        Text(">")
                            .font(fieldFont)
                            .foregroundStyle(Theme.color(for: agent))
                            .padding(.top, 4)
                            .accessibilityHidden(true)
                    }
                    MacComposerTextView(
                        text: Binding(get: { text }, set: {
                            text = $0
                            drafts.saveText($0, for: sessionId)
                        }),
                        placeholder: "Reply to \(agent.displayName)… (⏎ to send, ⇧⏎ for new line)",
                        hidesCaret: showsCursor,
                        terminal: terminal,
                        theme: theme,
                        onSend: { send() },
                        previousAgent: previousAgent, nextAgent: nextAgent, canFocus: status != .done, inputFocused: $inputFocused,
                        onPasteImages: { imgs in
                            for img in imgs {
                                attachments.append(MacPastedImage(image: img))
                            }
                        }
                    )
                    .frame(height: composerHeight)
                    .overlay(alignment: .topLeading) {
                        if showsCursor {
                            CodeBlockCursor(color: Theme.color(for: agent))
                                .font(fieldFont)
                                .padding(.leading, 7)
                                .padding(.top, 4)
                        }
                    }
                }
                .padding(.horizontal, 8)
                .padding(.vertical, 6)
                .background(theme.isCode ? Theme.surface : (terminal ? Theme.canvas : Color(nsColor: .controlBackgroundColor)), in: RoundedRectangle(cornerRadius: terminal && !theme.isCode ? 0 : theme.radius(8), style: .continuous))
                .overlay(
                    RoundedRectangle(cornerRadius: terminal && !theme.isCode ? 0 : theme.radius(8), style: .continuous)
                        .strokeBorder(theme.isCode ? Theme.border : Color(nsColor: .separatorColor), lineWidth: 1)
                )

                if canStop && isEmpty {
                    Button {
                        connection.interrupt(sessionId)
                    } label: {
                        Label("Stop", systemImage: "stop.fill")
                    }
                    .buttonStyle(.bordered)
                    .tint(Theme.error)
                    .help("Stop agent (⌘.)")
                } else {
                    Button {
                        send()
                    } label: {
                        Label("Send", systemImage: "arrow.up")
                    }
                    .buttonStyle(.borderedProminent)
                    .disabled(!canSend)
                    .help("Send message (⏎)")
                }
            }
            .padding(.horizontal, 16)
            .padding(.vertical, 10)
        }
        .agentKeyboardCommands(key: [sessionId, inputFocused && AgentNavigation.shouldSwitch(text: text, forced: false) ? "plain" : ""] + agentTargets) {
            AgentKeyboardCommands(plain: inputFocused && AgentNavigation.shouldSwitch(text: text, forced: false),
                                  previous: previousAgent, next: nextAgent)
        }
        .background(terminal || Theme.selected.isCode ? AnyShapeStyle(Theme.canvas) : AnyShapeStyle(.bar))
        .onAppear {
            text = drafts.text(for: sessionId)
            let draft = $text
            drafts.registerEditor(recallEditorID, for: sessionId, text: { draft.wrappedValue }) { prompt in
                draft.wrappedValue = ComposerDrafts.appending(prompt, to: draft.wrappedValue)
                return draft.wrappedValue
            }
        }
        .onDisappear { drafts.unregisterEditor(recallEditorID, for: sessionId) }
    }

    private func send() {
        guard canSend else { return }
        let draft = text
        let sentQuote = quote
        let pendingImages = attachments

        if pendingImages.isEmpty {
            submit(QuoteReply.compose(excerpt: sentQuote, text: draft), draft: draft, quote: sentQuote)
            return
        }

        attachments = []

        sending = true
        Task {
            defer { sending = false }
            var paths: [String] = []
            for (i, item) in pendingImages.enumerated() {
                if let tiff = item.image.tiffRepresentation,
                   let rep = NSBitmapImageRep(data: tiff),
                   let png = rep.representation(using: .png, properties: [:]) {
                    if let path = try? await connection.upload(session: sessionId, name: "pasted-\(i + 1).png", data: png) {
                        paths.append(path)
                    }
                }
            }
            let typed = draft.trimmingCharacters(in: .whitespacesAndNewlines)
            let body = typed.isEmpty ? [] : [typed]
            let lines = sentQuote == nil ? paths + body : body + paths
            submit(QuoteReply.compose(excerpt: sentQuote, text: lines.joined(separator: "\n")),
                   draft: draft, quote: sentQuote)
        }
    }

    private func submit(_ message: String, draft: String, quote: String?) {
        guard connection.sendPrompt(session: sessionId, text: message) else { return }
        drafts.clearSentQuote(quote, for: sessionId)
        if drafts.text(for: sessionId) == draft { drafts.saveText("", for: sessionId) }
        if text == draft { text = "" }
    }
}

private struct MacPastedImage: Identifiable {
    let id = UUID()
    let image: NSImage
}

/// Native AppKit NSTextView for the composer: Return sends, Shift+Return inserts newline, ⌘V pastes images.
private struct MacComposerTextView: NSViewRepresentable {
    @Binding var text: String
    let placeholder: String
    let hidesCaret: Bool
    let terminal: Bool
    let theme: AppTheme
    let onSend: () -> Void
    let previousAgent: (() -> Void)?
    let nextAgent: (() -> Void)?
    let canFocus: Bool
    @Binding var inputFocused: Bool
    let onPasteImages: ([NSImage]) -> Void

    @Environment(\.dynamicTypeSize) private var typeSize
    @Environment(\.terminalTextSize) private var terminalSize

    /// The conversation size when terminal, the app's step on the system size otherwise.
    private var inputFont: NSFont {
        if terminal { return terminalSize.nsFont(typeSize: typeSize) }
        let size = NSFont.systemFontSize * typeSize.macScale
        return theme.isCode ? .monospacedSystemFont(ofSize: size, weight: .regular) : .systemFont(ofSize: size)
    }

    private var inputColor: NSColor {
        theme.isCode ? NSColor(Theme.Palette.textPrimary.color(in: theme)) : .labelColor
    }

    func makeCoordinator() -> Coordinator {
        Coordinator(self)
    }

    func makeNSView(context: Context) -> NSScrollView {
        let scroll = NSScrollView()
        scroll.hasVerticalScroller = true
        scroll.autohidesScrollers = true
        scroll.drawsBackground = false
        scroll.borderType = .noBorder

        let tv = ComposerNSTextView()
        tv.delegate = context.coordinator
        tv.previousAgent = previousAgent
        tv.nextAgent = nextAgent
        tv.canFocus = canFocus
        tv.onFocusChanged = { [weak coordinator = context.coordinator] focused in
            DispatchQueue.main.async { coordinator?.parent.inputFocused = focused }
        }
        tv.onSend = onSend
        tv.onPasteImages = onPasteImages
        tv.placeholderText = placeholder
        tv.isRichText = false
        tv.allowsUndo = true
        tv.isAutomaticQuoteSubstitutionEnabled = false
        tv.isAutomaticDashSubstitutionEnabled = false
        tv.font = inputFont
        tv.textColor = inputColor
        tv.drawsBackground = false
        tv.isVerticallyResizable = true
        tv.isHorizontallyResizable = false
        tv.autoresizingMask = [.width]
        tv.textContainer?.widthTracksTextView = true
        tv.textContainerInset = NSSize(width: 2, height: 4)
        tv.string = text

        scroll.documentView = tv
        return scroll
    }

    func updateNSView(_ scroll: NSScrollView, context: Context) {
        context.coordinator.parent = self
        guard let tv = scroll.documentView as? ComposerNSTextView else { return }
        tv.previousAgent = previousAgent
        tv.nextAgent = nextAgent
        tv.canFocus = canFocus
        tv.onFocusChanged = { [weak coordinator = context.coordinator] focused in
            DispatchQueue.main.async { coordinator?.parent.inputFocused = focused }
        }
        tv.onSend = onSend
        tv.onPasteImages = onPasteImages
        let shownPlaceholder = hidesCaret ? "" : placeholder
        if tv.placeholderText != shownPlaceholder {
            tv.placeholderText = shownPlaceholder
            tv.needsDisplay = true
        }
        let coordinator = context.coordinator
        if hidesCaret, coordinator.caretColor == nil {
            coordinator.caretColor = tv.insertionPointColor
            tv.insertionPointColor = .clear
        } else if !hidesCaret, let caretColor = coordinator.caretColor {
            tv.insertionPointColor = caretColor
            coordinator.caretColor = nil
        }
        if tv.font != inputFont { tv.font = inputFont }
        if tv.textColor != inputColor { tv.textColor = inputColor }
        if tv.string != text {
            tv.string = text
            tv.needsDisplay = true
        }
    }

    final class Coordinator: NSObject, NSTextViewDelegate {
        var parent: MacComposerTextView
        var caretColor: NSColor?
        init(_ parent: MacComposerTextView) { self.parent = parent }

        func textDidChange(_ notification: Notification) {
            guard let tv = notification.object as? NSTextView else { return }
            parent.text = tv.string
            tv.needsDisplay = true
        }
    }

    final class ComposerNSTextView: NSTextView {
        var previousAgent: (() -> Void)?
        var nextAgent: (() -> Void)?
        var canFocus = true
        var onFocusChanged: ((Bool) -> Void)?

        override func becomeFirstResponder() -> Bool {
            let accepted = super.becomeFirstResponder()
            if accepted { onFocusChanged?(true) }
            return accepted
        }

        override func resignFirstResponder() -> Bool {
            let accepted = super.resignFirstResponder()
            if accepted { onFocusChanged?(false) }
            return accepted
        }
        var onSend: (() -> Void)?

        override func viewDidMoveToWindow() {
            super.viewDidMoveToWindow()
            NotificationCenter.default.removeObserver(self, name: NSWindow.didBecomeKeyNotification, object: nil)
            guard let window else { return }
            NotificationCenter.default.addObserver(self, selector: #selector(windowBecameKey(_:)),
                                                   name: NSWindow.didBecomeKeyNotification, object: window)
            restoreFocus()
        }

        @objc private func windowBecameKey(_ notification: Notification) {
            restoreFocus()
        }

        private func restoreFocus() {
            DispatchQueue.main.async { [weak self] in
                guard let self, canFocus, let window, window.isKeyWindow, window.attachedSheet == nil,
                      !isHiddenOrHasHiddenAncestor else { return }
                if let responder = window.firstResponder as? NSTextView,
                   !(responder is ComposerNSTextView) { return }
                window.makeFirstResponder(self)
            }
        }

        private func handleAgentShortcut(_ event: NSEvent) -> Bool {
            let flags = event.modifierFlags.intersection([.command, .option, .control, .shift])
            if (flags == .command || flags == [.command, .option]),
               AgentNavigation.shouldSwitch(text: string, forced: flags.contains(.option)),
               let action = event.keyCode == 123 ? previousAgent : event.keyCode == 124 ? nextAgent : nil {
                action()
                return true
            }
            return false
        }

        override func performKeyEquivalent(with event: NSEvent) -> Bool {
            (window?.firstResponder === self && handleAgentShortcut(event)) || super.performKeyEquivalent(with: event)
        }
        var onPasteImages: (([NSImage]) -> Void)?
        var placeholderText: String = ""

        override func keyDown(with event: NSEvent) {
            if handleAgentShortcut(event) { return }
            // Return / Enter without Shift or Option sends.
            if (event.keyCode == 36 || event.keyCode == 76) {
                let flags = event.modifierFlags.intersection(.deviceIndependentFlagsMask)
                if !flags.contains(.shift) && !flags.contains(.option) {
                    onSend?()
                    return
                }
            }
            super.keyDown(with: event)
        }

        override func paste(_ sender: Any?) {
            let pb = NSPasteboard.general
            if let objs = pb.readObjects(forClasses: [NSImage.self], options: nil) as? [NSImage],
               !objs.isEmpty,
               pb.string(forType: .string) == nil {
                onPasteImages?(objs)
                return
            }
            super.paste(sender)
        }

        override func draw(_ dirtyRect: NSRect) {
            super.draw(dirtyRect)
            if string.isEmpty, !placeholderText.isEmpty {
                let attrs: [NSAttributedString.Key: Any] = [
                    .font: font ?? NSFont.systemFont(ofSize: NSFont.systemFontSize),
                    .foregroundColor: NSColor.placeholderTextColor
                ]
                placeholderText.draw(at: NSPoint(x: textContainerInset.width + 5, y: textContainerInset.height), withAttributes: attrs)
            }
        }
    }
}
