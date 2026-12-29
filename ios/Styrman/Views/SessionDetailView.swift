import AVFoundation
import CoreTransferable
import GameController
import PhotosUI
import QuickLook
import SwiftUI
import UniformTypeIdentifiers

struct SessionDetailView: View {
    @Environment(DaemonConnection.self) private var connection
    @Environment(Machines.self) private var machines
    @Environment(\.openInFamily) private var openInFamily
    @Environment(\.conversationFocusBlocked) private var focusBlocked
    @Environment(\.scenePhase) private var scenePhase
    let sessionId: String
    /// The boat and crew strip over the conversation: off when a FamilyHost draws
    /// them itself (so they stay still while the conversation changes).
    var familyHeader = true
    @State private var foregroundConversationId = UUID()
    @State private var speaker = Speaker.shared
    /// Hands-free replies and dictation for this session (off until switched on here).
    @State private var walk: WalkMode?
    /// Set once the history has loaded: the newest reply at that point. Only replies
    /// after it are read aloud automatically.
    @State private var baseline: String??
    @State private var showReadOnlyHelp = false
    @AppStorage(ConversationStyle.key) private var conversationStyle = ConversationStyle.defaultValue
    @AppStorage(ConversationStyle.workbenchKey) private var workbenchTerminalDefault = false
    @Environment(\.inWorkbench) private var inWorkbench
    private var terminalLook: Bool { conversationStyle == .terminal || (inWorkbench && workbenchTerminalDefault) }
    @AppStorage(TextFirst.key) private var textFirst = TextFirst.defaultOn
    @AppStorage(TerminalLook.sizeKey) private var terminalSize = TerminalLook.Size.standard
    @State private var confirmEnd = false
    @State private var showTerminal = false
    @State private var showBrief = false
    @State private var giveGoal = false
    @State private var showAskPeers = false
    @State private var showChanges = false
    @State private var showResume = false
    /// A terminal of your own in this session's folder ("Open terminal here").
    @State private var showOwnTerminal = false
    /// A reply's code to type into the session's own terminal.
    @State private var runInTerminal: String?
    @State private var inlineCodeChoice: String?
    @State private var luntaMissing = false
    @State private var showFiles = false
    @State private var showModel = false
    @State private var showUsage = false
    @State private var showClaimSheet = false
    @State private var demoDrafts = ComposerDrafts(defaults: nil)
    private var drafts: ComposerDrafts { connection.isDemo ? demoDrafts : .standard }
    @State private var composerPrefill: String?
    @State private var recallEditorID = UUID()
    @State private var composerFocusGeneration = 0
    @State private var renaming: SessionSummary?
    /// A file a reply names, fetched from the Mac for preview.
    @State private var mentioned: URL?
    @State private var webPreview: WebPreviewURL?
    /// The file being fetched for that (its name), while it loads.
    @State private var opening: String?
    /// Scrolled to (near) the end: new text is followed. Scrolled up to read, the
    /// conversation stays where you are while the reply is written.
    @State private var atBottom = true
    /// Whether you're scrolling (dragging, or it's still gliding).
    @State private var scrollPhase: ScrollPhase = .idle
    @State private var pin = GesturePin()
    private var userScrolling: Bool { scrollPhase == .interacting || scrollPhase == .decelerating }
    /// How many of the latest rows to draw (more with "Show earlier"). It opens
    /// with the newest few, so switching sessions is instant, and fills in the rest
    /// above, out of sight, a moment later.
    @State private var shown = Self.firstRows
    #if targetEnvironment(macCatalyst)
    private static let firstRows = 14
    #else
    private static let firstRows = 30
    #endif
    private static let page = 150
    /// How many rows to fill in after opening. A very long session gets fewer: the
    /// stack isn't lazy, so every update lays out every row drawn.
    /// How many older rows "Show earlier" adds.
    private static let earlier = 12
    /// The row that was on top before "Show earlier": it stays where it was.
    @State private var keepAt: String?
    @State private var earlierPosition: (anchors: [ConversationRows.Anchor], shown: Int)?
    @State private var unopenedTimeline = SessionTimeline(sessionId: "")
    private struct ReplyPosition: Equatable {
        let id: String?
        let historyBefore: UInt64?
    }
    /// Which (session, machine) we last called `watch` on, so switching without
    /// destroying the view unsubscribes the right pair.
    @State private var watchedTarget: (id: String, connection: DaemonConnection)?
    @Environment(\.dismiss) private var dismiss
    /// The same object every render: a fresh closure in the environment redrew
    /// every view reading it (each tool row) on every streamed token.
    @State private var focusRestorer = ConversationFocusRestorer()

    private var composerBlocked: Bool {
        focusBlocked || showTerminal || showBrief || giveGoal || showAskPeers || showChanges || showResume ||
        showOwnTerminal || showFiles || showModel || showUsage || showClaimSheet ||
        confirmEnd || renaming != nil || mentioned != nil || inlineCodeChoice != nil || webPreview != nil
    }

    private func agentTarget(_ direction: Int) -> String? {
        // Order only: reading helpers' timelines here redrew this view on every
        // token a helper streamed, and scanned their whole conversations each time.
        let sessions = connection.sessionsForNavigation
        let crew = CrewGraph.build(for: sessionId, in: sessions, timelineFor: { _ in nil })
        return AgentNavigation.target(from: sessionId, direction: direction, sessions: sessions,
                                      position: { crew?.position(of: $0) })
    }

    private func agentAction(_ direction: Int) -> (() -> Void)? {
        guard let target = agentTarget(direction) else { return nil }
        return {
            if let openInFamily { openInFamily(target) }
            else { machines.open(session: target) }
        }
    }

    private func latestReply(_ timeline: SessionTimeline) -> (id: String, text: String)? {
        // Observes replies only: reading the items redrew this view for every event.
        timeline.latestReply
    }

    /// Walk mode, switched on: catch up with where the session is (a request to
    /// answer, or the reply that's waiting for you).
    private func voiceControls() -> WalkMode {
        if let walk { return walk }
        let controls = WalkMode()
        walk = controls
        return controls
    }

    private func startWalk(_ timeline: SessionTimeline, summary: SessionSummary) {
        let walk = voiceControls()
        walk.turnOn(agent: summary.agent, connection: connection, machines: machines, session: sessionId)
        Task { await speaker.refreshMac() }
        if let p = timeline.openPermissions.last {
            walk.approvalNeeded(p, summary: summary)
        } else if summary.status == .waiting, let r = latestReply(timeline) {
            walk.turnEnded(replyId: r.id, text: r.text)
        } else {
            walk.beginListening()
        }
    }

    private func openMentioned(_ path: String) {
        guard opening == nil else { return }
        let name = (path as NSString).lastPathComponent
        withAnimation(.snappy) { opening = name }
        Task {
            defer { withAnimation(.snappy) { opening = nil } }
            do {
                mentioned = try await connection.mentionedFile(session: sessionId, path: path)
            } catch {
                connection.lastError = "Couldn't open \((path as NSString).lastPathComponent): \(error.localizedDescription)"
            }
        }
    }

    var body: some View {
        let timeline = connection.existingTimeline(for: sessionId) ?? unopenedTimeline
        let summary = connection.session(sessionId)
        let agent = summary?.agent ?? .unknown
        let permission = timeline.openPermissions.last
        let latestReplyId = timeline.latestReplyID
        let followUp = followUpDraft(timeline, summary: summary)
        let base = withSessionSheets(
            conversation(timeline, summary: summary, agent: agent, latestReplyId: latestReplyId,
                         followUpReplyId: followUp?.ready?.replyID)
                // Reply links can open a file, preview a local page, or offer command actions.
                .environment(\.openURL, OpenURLAction { url in
                    if !connection.isDemo, let preview = WebPreviewURL(httpURL: url) {
                        webPreview = preview
                        return .handled
                    }
                    if url.scheme?.lowercased() == LuntaLink.scheme {
                        // Only the lunta://open shape is linked; if Lunta isn't there, say so.
                        LuntaLink.open(url) { opened in if !opened { luntaMissing = true } }
                        return .handled
                    }
                    if let code = InlineCommand.text(for: url) {
                        inlineCodeChoice = code
                        return .handled
                    }
                    guard let path = FilePreviewRoute.mentionedPath(for: url) else { return .systemAction }
                    openMentioned(path)
                    return .handled
                })
                .confirmationDialog("Code", isPresented: Binding(
                    get: { inlineCodeChoice != nil },
                    set: { if !$0 { inlineCodeChoice = nil } }
                ), titleVisibility: .hidden, presenting: inlineCodeChoice) { code in
                    CodeActionButtons(code: code, canRun: true) { code in
                        connection.codeRun = .init(session: sessionId, text: code)
                    }
                }
                .modifier(DocumentFilePreview(file: $mentioned))
                .alert("Lunta isn't installed", isPresented: $luntaMissing) {
                    Button("OK", role: .cancel) {}
                } message: {
                    Text("This link opens a paper in Lunta on this device.")
                }
                // Fetching it from the Mac takes a moment: say so.
                .overlay(alignment: .top) {
                    if let opening {
                        HStack(spacing: 8) {
                            ProgressView().controlSize(.small)
                            Text("Opening \(opening)…").font(.footnote.weight(.medium)).lineLimit(1)
                        }
                        .padding(.horizontal, 14).padding(.vertical, 9)
                        .floatingSurface(.regularMaterial, in: Capsule())
                        .padding(.top, 8)
                        .transition(.move(edge: .top).combined(with: .opacity))
                        .accessibilityElement(children: .combine)
                    }
                }
                .navigationTitle(summary.map { $0.name ?? $0.repoName } ?? "Session")
                .renameSession($renaming)
                .navigationBarTitleDisplayMode(.inline)
                .toolbarBackground(Theme.canvas, for: .navigationBar),
            agent: agent,
            summary: summary
        )
        base
        #if DEBUG
        // Screenshots (simulator): STYR_SHOW=terminal opens the terminal of the opened session.
        .task {
            switch ProcessInfo.processInfo.environment["STYR_SHOW"] {
            case "terminal": try? await Task.sleep(for: .seconds(6)); showTerminal = true
            case "own-terminal": try? await Task.sleep(for: .seconds(1)); showOwnTerminal = true
            case "changes": try? await Task.sleep(for: .seconds(6)); showChanges = true
            default: break
            }
        }
        #endif
        .confirmationDialog("End this session?", isPresented: $confirmEnd, titleVisibility: .visible) {
            Button("End session", role: .destructive) {
                connection.endSession(sessionId)
                dismiss()
            }
        } message: {
            Text(EndSessionText.message(summary))
        }
        .toolbarBackground(.visible, for: .navigationBar)
        .toolbar { if let summary { toolbarItems(summary) } }
        #if targetEnvironment(macCatalyst)
        .navigationTitle(summary.map { $0.name ?? $0.repoName } ?? "")
        .navigationSubtitle(summary.map(macSubtitle) ?? "")
        .background {
            MacWindowConfigurator(
                title: summary.map { $0.name ?? $0.repoName } ?? "Styrman",
                subtitle: summary.map(macSubtitle) ?? ""
            )
        }
        .onChange(of: machines.macCommand?.id) { _, _ in
            guard machines.activeSessionId == sessionId, let cmd = machines.macCommand?.command else { return }
            handleMacCommand(cmd, timeline: timeline, summary: summary)
        }
        #endif
        .overlay(alignment: .top) {
            let error = connection.lastError
            let feedback = connection.replyCaptureFeedback
            let success = feedback?.session == sessionId ? feedback?.message : nil
            if let message = error ?? success {
                Text(message)
                    .font(.footnote).padding(.horizontal, 12).padding(.vertical, 8)
                    .floatingSurface(.thinMaterial, in: Capsule())
                    .padding(.top, 8)
                    .allowsHitTesting(error != nil)
                    .task(id: error) {
                        guard error != nil else { return }
                        do { try await Task.sleep(for: .seconds(3)) } catch { return }
                        connection.lastError = nil
                    }
            }
        }
        .safeAreaInset(edge: .top, spacing: 0) {
            VStack(spacing: 0) {
                if let title = summary?.formTitle {
                    SessionFormBanner(title: title, session: sessionId, connection: connection)
                }
                if let summary, summary.longSession != nil {
                    LongSessionBanner(summary: summary, connection: connection) { target in
                        if let openInFamily { openInFamily(target) }
                        else { machines.open(session: target) }
                    }
                }
                if let answer = summary?.leadAnswer {
                    LeadAnswerRow(session: sessionId, answer: answer, connection: connection)
                }
                WorkStrip(session: sessionId, work: connection.work(for: sessionId), connection: connection) { target in
                    if let openInFamily { openInFamily(target) }
                    else { machines.open(session: target) }
                }
            }
        }
        .safeAreaInset(edge: .bottom) {
            bottomBar(timeline, summary: summary, permission: permission, followUp: followUp)
            .environment(\.terminalLook, terminalLook)
            .environment(\.terminalFont, terminalSize.font)
            .environment(\.terminalAccent, Theme.color(for: agent))
            .animation(.snappy, value: permission?.request)
        }
        .onChange(of: followUp, initial: true) { _, resolved in
            // Remember a completion even if the cached history is later evicted.
            guard let resolved, resolved.ready != nil,
                  let saved = drafts.followUp(for: sessionId), saved.ready == nil,
                  saved.turnStart == resolved.turnStart, saved.text == resolved.text,
                  saved.attachmentPaths == resolved.attachmentPaths else { return }
            drafts.saveFollowUp(resolved, for: sessionId)
        }

        #if os(iOS)
        .background(LooksWrongPlace(conversation: foregroundConversationId))
        #endif
        .onAppear {
            syncForegroundConversation()
            syncWatch()
            // Wake the Mac's voice now, so a reply read aloud starts without a wait.
            if speaker.autoRead { Task { await speaker.refreshMac() } }
        }
        #if DEBUG
        .task(id: sessionId) {
            SwitchSignpost.end(sessionId)
        }
        #endif
        .onChange(of: sessionId) { _, _ in
            syncForegroundConversation()
            walk?.turnOff()
            speaker.stop()
            shown = Self.firstRows
            earlierPosition = nil
            keepAt = nil
            atBottom = true
            scrollPhase = .idle
            opening = nil
            mentioned = nil
            webPreview = nil
            showTerminal = false
            showChanges = false
            showFiles = false
            showModel = false
            showUsage = false
            confirmEnd = false
            renaming = nil
            let tl = connection.timeline(for: sessionId)
            baseline = tl.isLive ? .some(tl.latestReplyID) : nil
            syncWatch()
        }
        // Opened before its machine was known (a notification as the app starts):
        // follow it on the machine that turned out to have it.
        .onChange(of: ObjectIdentifier(connection)) { _, _ in
            syncForegroundConversation()
            walk?.turnOff()
            earlierPosition = nil
            keepAt = nil
            syncWatch()
        }
        .onChange(of: scenePhase) { _, phase in
            syncForegroundConversation()
            if phase != .active { walk?.takeOver() }
        }
        .onChange(of: timeline.isLive, initial: true) { _, live in
            if live, baseline == nil { baseline = .some(latestReplyId) }
            if live { loadFollowUpHistory(timeline) }
            else { earlierPosition = nil }
        }
        .onDisappear {
            machines.foregroundConversations.removeValue(forKey: foregroundConversationId)
            walk?.turnOff()
            if let prev = watchedTarget {
                prev.connection.unwatch(prev.id)
                watchedTarget = nil
            }
            speaker.stop()
        }
        // Read new replies aloud as they arrive (when switched on; walk mode reads
        // at the end of the turn instead).
        .onChange(of: ReplyPosition(id: latestReplyId, historyBefore: timeline.historyBefore)) { old, new in
            if old.historyBefore != new.historyBefore, let before = old.historyBefore,
               let id = new.id.flatMap(UInt64.init), id < before {
                if timeline.isLive { baseline = .some(new.id) }
                return
            }
            guard let seen = baseline, let id = new.id, id != seen else { return }
            baseline = .some(id)
            if speaker.autoRead, walk?.isOn != true, let latest = latestReply(timeline), latest.id == id {
                speaker.speak(latest.text, id: id, agent: agent)
            }
        }
        .modifier(walkTriggers(summary: summary, timeline: timeline, replyId: latestReplyId, permission: permission))
        .environment(\.restoreConversationFocus, focusRestorer)
        .onAppear { focusRestorer.action = { composerFocusGeneration += 1 } }
    }

    private func syncForegroundConversation() {
        machines.foregroundConversations[foregroundConversationId] = scenePhase == .active
            ? (sessionId, connection.credentials?.deviceId) : nil
    }

    private func syncWatch() {
        if let prev = watchedTarget, prev.id == sessionId, prev.connection === connection { return }
        if let prev = watchedTarget { prev.connection.unwatch(prev.id) }
        connection.watch(sessionId)
        watchedTarget = (sessionId, connection)
    }

    /// What walk mode follows: the turn ending (the session waits for you, with its
    /// latest reply), a request to answer on screen, the agent starting again.
    private func walkTriggers(summary: SessionSummary?, timeline: SessionTimeline, replyId: String?,
                              permission p: PermissionItem?) -> WalkTriggers {
        WalkTriggers(
            turnEnded: summary?.status == .waiting ? replyId : nil,
            approval: p?.request,
            working: summary?.status == .working,
            onTurnEnded: {
                if let reply = latestReply(timeline), reply.id == replyId {
                    walk?.turnEnded(replyId: reply.id, text: reply.text)
                }
            },
            onApproval: { if let p, let summary { walk?.approvalNeeded(p, summary: summary) } },
            onWorking: { walk?.agentStarted() })
    }

    /// To the newest message, again once the rows have been laid out: a single jump
    /// on opening landed above the end while long replies and cards were still
    /// being measured, and you had to scroll down yourself.
    private func landAtEnd(_ proxy: ScrollViewProxy) {
        Task { @MainActor in
            for ms in [30, 150, 450] {
                try? await Task.sleep(for: .milliseconds(ms))
                guard atBottom else { return }
                proxy.scrollTo("bottom", anchor: .bottom)
            }
        }
    }

    private func followUpDraft(_ timeline: SessionTimeline, summary: SessionSummary?) -> FollowUpDraft? {
        guard var draft = drafts.followUp(for: sessionId) else { return nil }
        draft.ready = timeline.followUpCompletion(for: draft, summary: summary)
        return draft
    }

    private func loadFollowUpHistory(_ timeline: SessionTimeline) {
        if let before = timeline.historyBefore, let draft = drafts.followUp(for: sessionId),
           draft.ready == nil, draft.turnStart < before {
            connection.requestEarlierHistory(sessionId)
        }
    }

    private func conversation(_ timeline: SessionTimeline, summary: SessionSummary?, agent: AgentKind,
                              latestReplyId: String?, followUpReplyId: String?) -> some View {
        let codeAgentTint = Theme.selected.isCode ? summary.map { Theme.color(for: $0.agent) } : nil
        return ScrollViewReader { proxy in
            ScrollView {
                if !timeline.loaded {
                    // First load: a calm placeholder, not a black screen and a jumping list.
                    VStack(spacing: 10) {
                        SailingBoat(width: 90)
                        Text(connection.state == .connected ? "Loading conversation…" : "Waiting for your Mac…")
                            .font(.footnote).foregroundStyle(.secondary)
                    }
                    .frame(maxWidth: .infinity).padding(.top, 160)
                } else {
                    messages(timeline, summary: summary, agent: agent, latestReplyId: latestReplyId,
                             followUpReplyId: followUpReplyId)
                        .padding(.horizontal, Theme.Spacing.lg)
                        .padding(.vertical, Theme.Spacing.md)
                        .containerRelativeFrame(.horizontal, alignment: .leading) { width, _ in
                            terminalLook ? width : min(width, Theme.readingWidth)
                        }
                        .clipped()
                        .frame(maxWidth: .infinity)
                        .transition(.opacity)
                }
            }
            // Open at the end. As content grows: at the end, stay at the end (smoothly,
            // no jump per update); scrolled up, don't move what you're reading. Nor
            // while your finger moves it (or it glides): rows arriving then slid the
            // conversation under your finger; it follows again once it comes to rest.
            .defaultScrollAnchor(.bottom, for: .initialOffset)
            .defaultScrollAnchor(atBottom && !userScrolling ? .bottom : .top, for: .sizeChanges)
            .onScrollPhaseChange { old, phase in
                let wasUser = old == .interacting || old == .decelerating
                let isUser = phase == .interacting || phase == .decelerating
                if isUser, !wasUser {
                    earlierPosition = nil
                    pin.begin(atBottom: atBottom, offset: pin.lastOffset)
                }
                scrollPhase = phase
                if wasUser, !isUser, pin.end() {
                    // A touch that only watched the conversation grow: it still follows.
                    atBottom = true
                    proxy.scrollTo("bottom", anchor: .bottom)
                }
            }
            // At the end or not, from where it's scrolled. Not while content grows:
            // a reply or tool card arriving makes the view look scrolled up for a
            // moment, and must not stop it following.
            .onScrollGeometryChange(for: ScrollSpot.self) { g in
                // The visible part ends above the input bar (the bottom inset); offsets
                // alone leave out the space under the navigation bar.
                let remaining = g.contentSize.height - (g.visibleRect.maxY - g.contentInsets.bottom)
                return ScrollSpot(near: remaining <= 32, atEnd: remaining <= 1, height: g.contentSize.height,
                                  offset: g.visibleRect.minY)
            } action: { old, new in
                // Your scrolling counts; the jump's own animation (passing through
                // "not at the end") doesn't.
                pin.lastOffset = new.offset
                if userScrolling { pin.moved(offset: new.offset) }
                // Height growing under a resting finger is not you scrolling up.
                let yours = userScrolling && !pin.holdsBottom
                if new.near != atBottom, new.near || yours || (scrollPhase == .idle && new.height == old.height) {
                    atBottom = new.near
                }
                if atBottom, scrollPhase == .idle, new.height > old.height, !new.atEnd {
                    proxy.scrollTo("bottom", anchor: .bottom)
                }
            }
            .overlay(alignment: .bottomTrailing) {
                // Animated here only: on the whole ScrollView, each flip of `atBottom`
                // while a reply grows animated the conversation's position too, so it
                // looked dragged up and let go.
                ZStack {
                if !atBottom && timeline.loaded {
                    Button {
                        // Follow again from now on. While a reply grows, the animated
                        // jump can land short of the end: land there once it's done.
                        atBottom = true
                        withAnimation(.easeOut(duration: 0.25)) { proxy.scrollTo("bottom", anchor: .bottom) }
                        Task { @MainActor in
                            try? await Task.sleep(for: .milliseconds(350))
                            if atBottom { proxy.scrollTo("bottom", anchor: .bottom) }
                        }
                    } label: {
                        Image(systemName: "arrow.down")
                            .font(.body.weight(.semibold))
                            .padding(11)
                            .floatingSurface(.thinMaterial, in: Circle())
                    }
                    .tint(Theme.color(for: agent))
                    .padding(14)
                    .transition(.opacity.combined(with: .scale(scale: 0.8)))
                    .accessibilityLabel("Jump to the latest")
                }
                }
                .animation(.easeOut(duration: 0.2), value: atBottom)
            }
            .animation(.easeOut(duration: 0.2), value: timeline.loaded)
            .safeAreaInset(edge: .top, spacing: 0) {
                VStack(spacing: 0) {
                if let substitution = summary?.size?.substitution {
                    Label(substitution, systemImage: "arrow.triangle.swap")
                        .font(.subheadline)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .padding()
                        .background(.regularMaterial)
                }
                if let summary, let out = summary.outOfBudget {
                    OutOfBudgetBanner(summary: summary, out: out)
                }
                if let summary, summary.agentUpdated {
                    AgentUpdatedNote(summary: summary)
                }
                if familyHeader, let summary {
                    SessionCrewHeader(summary: summary)
                }
                }
            }
            .environment(\.codeAgentTint, codeAgentTint)
            .background(SessionBackground(codeAgentTint: codeAgentTint))
            #if !targetEnvironment(macCatalyst)
            // Like the Claude app: drag the conversation down to pull the keyboard away,
            // or tap the conversation to dismiss it. On the Mac there's no keyboard to
            // dismiss, and resigning first responder on every click breaks text selection
            // (⌘C / Edit → Copy) and strips focus from the message box (⌘V / Edit → Paste).
            .scrollDismissesKeyboard(.interactively)
            .simultaneousGesture(TapGesture().onEnded {
                UIApplication.shared.sendAction(#selector(UIResponder.resignFirstResponder), to: nil, from: nil, for: nil)
            })
            #endif
            // A message you send always brings you to the end.
            .onChange(of: timeline.pending.count) { old, new in
                guard new > old else { return }
                atBottom = true
                withAnimation(.easeOut(duration: 0.2)) { proxy.scrollTo("bottom", anchor: .bottom) }
            }
            .onChange(of: shown) {
                guard let id = keepAt else { return }
                keepAt = nil
                proxy.scrollTo(id, anchor: .top)
            }
            .onChange(of: timeline.historyBefore) { old, _ in
                loadFollowUpHistory(timeline)
                guard old != nil, let position = earlierPosition else { return }
                earlierPosition = nil
                keepAt = ConversationRows.findAnchor(position.anchors, timeline: timeline,
                                                     textFirst: textFirst, status: summary?.status,
                                                     shown: position.shown + Self.earlier)
                shown = position.shown + Self.earlier
                if let id = keepAt {
                    // The count may already match (a page that mostly updated
                    // existing rows). Restore once the prepended rows are laid out.
                    Task { @MainActor in
                        await Task.yield()
                        guard keepAt == id else { return }
                        keepAt = nil
                        proxy.scrollTo(id, anchor: .top)
                    }
                }
            }
            // Only the latest `shown` rows are drawn. Scrolled up, a new row must not
            // push the oldest out at the top: that moves what you're reading. Counted
            // in the rows drawn: text first folds steps and remarks into a turn's work
            // line, so counting the history's rows drew extra rows in at the top.
            // Watched in its own view: reading the rows here made this whole view re-run
            // with every rebuild of the timeline.
            .background {
                RowGrowthWatcher(timeline: timeline, textFirst: textFirst, status: summary?.status) { added in
                    if !atBottom { shown += added }
                }
            }
            // Switching sessions without recreating the ScrollView: land at the bottom.
            .onChange(of: sessionId) { _, _ in
                atBottom = true
                proxy.scrollTo("bottom", anchor: .bottom)
                landAtEnd(proxy)
            }
            // Opened before its conversation arrived: the end once it's there (the
            // initial anchor was spent on the "Loading…" placeholder).
            .onChange(of: timeline.loaded) { _, loaded in
                guard loaded else { return }
                atBottom = true
                landAtEnd(proxy)
            }
            .onAppear { if timeline.loaded { landAtEnd(proxy) } }
            // The scroll anchors place the first page. Fill in the older rows
            // after the switch, and cancel the fill if this session closes first.
            .task(id: timeline.loaded) {
                // The Mac switches sessions often: it keeps to the first rows (older
                // ones with "Show earlier"), with no second layout after the switch.
                #if targetEnvironment(macCatalyst)
                return
                #endif
                guard timeline.loaded else { return }
                do { try await Task.sleep(for: .milliseconds(400)) } catch { return }
                let fillRows = timeline.items.count > SessionTimeline.throttledAbove ? 60 : Self.page
                if atBottom, shown < fillRows { shown = fillRows }
            }
        }
    }

    private func messages(_ timeline: SessionTimeline, summary: SessionSummary?, agent: AgentKind,
                          latestReplyId: String?, followUpReplyId: String?) -> some View {
        // Its own view, compared by value: it redraws when the conversation changes
        // (at most 4 times a second in a big session), not with every redraw of this
        // view (a session's status line, any session's update, the input bar).
        ConversationRows(timeline: timeline, sessionId: sessionId, agent: agent, status: summary?.status,
                         cwd: summary?.cwd, latestReplyId: latestReplyId, textFirst: textFirst,
                         terminalLook: terminalLook, shown: shown, role: summary?.role,
                         quoteDrafts: summary?.acceptsPrompts == true && summary?.status != .done ? drafts : nil,
                         recallEditorID: recallEditorID,
                         followUpReplyId: followUpReplyId,
                         terminalMenuOpen: summary?.terminalMenuOpen == true,
                         terminalCanTypeNow: summary?.canTypeNow == true) { keep in
            let count = ConversationRows.rowCount(timeline, textFirst: textFirst, status: summary?.status)
            if count <= shown, connection.requestEarlierHistory(sessionId) {
                atBottom = false
                let anchors = ConversationRows.anchors(timeline, textFirst: textFirst, status: summary?.status, shown: shown)
                earlierPosition = (Array(anchors.prefix(Self.earlier)), count)
                return
            }
            // A few messages more, and the one you were at stays put.
            keepAt = keep
            shown += Self.earlier
        }
        .equatable()
        .environment(\.terminalLook, terminalLook)
        .environment(\.terminalFont, terminalSize.font)
        .environment(\.terminalTextSize, terminalSize)
        .environment(\.replyCaptureContext, summary?.cwd.flatMap { folder in
            guard !folder.isEmpty else { return nil }
            return ReplyCaptureContext(session: sessionId, folder: folder, machine: connection.credentials?.deviceId)
        })
    }

    /// The session whose goal brief this one shares: its asker, if it's a helper.
    private var briefLead: String {
        BriefModel.lead(for: sessionId, in: connection.sessionsForNavigation, briefs: connection.briefs)
    }

    @ViewBuilder
    private func withSessionSheets<Content: View>(_ content: Content, agent: AgentKind, summary: SessionSummary?) -> some View {
        content
            .waitingSheet(item: $webPreview, onDismiss: { focusRestorer() }) { target in
                WebPreviewSheet(target: target, connection: connection)
                    .macSheet(width: 940, height: 680)
            }
            .conversationSheet(isPresented: $showTerminal) {
                TerminalSheet(sessionId: sessionId, agent: agent)
                    .macSheet(width: 760, height: 540)
            }
            .conversationSheet(isPresented: $showModel) {
                ModelSheet(sessionId: sessionId, agent: agent)
                    .macSheet(width: 440, height: 380)
            }
            .conversationSheet(isPresented: $showUsage) {
                UsageView()
                    .macSheet(width: 520, height: 560)
            }
            #if !targetEnvironment(macCatalyst)
            .background { familyShortcuts }
            #endif
            .conversationSheet(isPresented: $showAskPeers) {
                AskPeersSheet(sessionId: sessionId) { prefix in composerPrefill = prefix }
                    .macSheet(width: 480, height: 480)
            }
            .conversationSheet(isPresented: $giveGoal) {
                GiveGoalForm(leadName: connection.session(sessionId)?.name, blocker: {
                    connection.goalBlocker(for: connection.session(sessionId))
                }) { text in
                    connection.sendPrompt(session: sessionId, text: text)
                }
            }
            .conversationSheet(isPresented: $showBrief) {
                NavigationStack {
                    BriefView(session: briefLead, open: { id in
                        showBrief = false
                        if id != sessionId { machines.requestedSession = id }
                    })
                    .toolbar {
                        ToolbarItem(placement: .cancellationAction) {
                            Button("Close") { showBrief = false }
                                .keyboardShortcut(.cancelAction)
                        }
                    }
                }
                .macSheet(width: 600, height: 580)
            }
            .task(id: connection.state) {
                guard connection.state == .connected else { return }
                while !Task.isCancelled {
                    connection.refreshUsage()
                    do { try await Task.sleep(for: .seconds(120)) } catch { return }
                }
            }
            .conversationSheet(isPresented: $showOwnTerminal) {
                NavigationStack {
                    TerminalScreen(place: .session(id: sessionId, folder: summary?.cwd),
                                   initialInput: runInTerminal)
                }
                .environment(connection)
                .macSheet(width: 860, height: 600)
            }
            // A code block's "Run in terminal": open this session's terminal with it typed.
            .environment(\.codeRunSession, sessionId)
            .onChange(of: connection.codeRun) { _, request in
                guard let request, request.session == sessionId else { return }
                connection.codeRun = nil
                runInTerminal = request.text
                showOwnTerminal = true
            }
            .onChange(of: showOwnTerminal) { _, open in
                if !open { runInTerminal = nil }
            }
            .conversationSheet(isPresented: $showResume) {
                ResumeSheet(session: sessionId, agent: agent, canStop: summary?.canEnd == true)
                    .macSheet(width: 560, height: 580)
            }
            .conversationSheet(isPresented: $showChanges) {
                ChangesSheet(sessionId: sessionId, agent: agent, cwd: summary?.cwd)
                    .macSheet(width: 720, height: 600)
            }
            .conversationSheet(isPresented: $showFiles) {
                FilesSheet(sessionId: sessionId, cwd: summary?.cwd) { mention in
                    showFiles = false
                    composerPrefill = mention
                }
                    .macSheet(width: 540, height: 520)
            }
    }

    #if targetEnvironment(macCatalyst)
    private func handleMacCommand(_ cmd: Machines.MacCommand, timeline: SessionTimeline, summary: SessionSummary?) {
        switch cmd {
        case .approveOpen:
            guard let perm = timeline.openPermissions.last,
                  !perm.isQuestion, !perm.isTerminalWait,
                  !connection.isApproverOnlyForCurrentUser(tool: perm.tool, cwd: summary?.cwd),
                  let allow = perm.options.first(where: { $0.kind == .allowOnce })
                    ?? perm.options.first(where: { $0.kind.isAllow }) else { break }
            _ = connection.resolvePermission(session: sessionId, request: perm.request, option: allow.id)
        case .denyOpen:
            guard let perm = timeline.openPermissions.last,
                  !perm.isQuestion, !perm.isTerminalWait,
                  !connection.isApproverOnlyForCurrentUser(tool: perm.tool, cwd: summary?.cwd),
                  let deny = perm.options.first(where: { $0.kind == .rejectOnce })
                    ?? perm.options.first(where: { $0.kind == .rejectAlways }) else { break }
            _ = connection.resolvePermission(session: sessionId, request: perm.request, option: deny.id)
        case .stopActive:
            if let summary, (summary.status == .working || summary.status == .needsApproval), summary.hasLiveControls {
                connection.interrupt(sessionId)
            }
        case .renameActive:
            if let summary { renaming = summary }
        case .stopSharingActive:
            connection.stopSharing(sessionId)
            dismiss()
        case .openFamily(let index):
            let family = Self.family(of: sessionId, in: connection.sessions)
            if family.indices.contains(index), family[index] != sessionId {
                machines.requestedSession = family[index]
            }
        default:
            break
        }
    }
    #endif

    /// The Mac window's subtitle: "repo · machine · status" (omitting repo if it is already the title).
    private func macSubtitle(_ s: SessionSummary) -> String {
        var parts: [String] = []
        if s.name != nil { parts.append(s.repoName) }
        if !connection.host.isEmpty { parts.append(connection.host) }
        parts.append(Theme.label(for: s.status))
        if let mode = s.mode.flatMap(PermissionMode.init), mode != .manual { parts.append(mode.short) }
        if let size = s.size?.size { parts.append("\(size.label) task") }
        return parts.joined(separator: " · ")
    }

    /// Where the ⋯ menu goes: the Mac's toolbar takes it as a primary action.
    private static var menuPlacement: ToolbarItemPlacement {
        #if targetEnvironment(macCatalyst)
        .primaryAction
        #else
        .topBarTrailing
        #endif
    }

    @ToolbarContentBuilder
    private func toolbarItems(_ summary: SessionSummary) -> some ToolbarContent {
            // The Mac's toolbar can't take a custom title that changes size (it
            // crashes laying it out): there the window's title and subtitle say it.
            #if !targetEnvironment(macCatalyst)
            ToolbarItem(placement: .principal) {
                HStack(spacing: Theme.Spacing.sm) {
                    AgentSquareAvatar(agent: summary.agent, size: 28, radius: 8)
                    VStack(alignment: .leading, spacing: 1) {
                        HStack(spacing: 5) {
                            Text(summary.name ?? summary.repoName)
                            if summary.ownBranch != nil {
                                Image(systemName: "arrow.triangle.branch")
                                    .foregroundStyle(Theme.textSecondary)
                                    .accessibilityLabel("Own branch")
                            }
                        }
                            .font(.subheadline.weight(.semibold))
                            .foregroundStyle(Theme.textPrimary)
                            .lineLimit(1)
                        HStack(spacing: 4) {
                            if summary.name != nil {
                                Text(summary.repoName).foregroundStyle(Theme.textSecondary).lineLimit(1)
                                Text("·").foregroundStyle(.tertiary)
                            }
                            if machines.several && !connection.host.isEmpty {
                                Text(connection.host).foregroundStyle(Theme.textSecondary).lineLimit(1)
                                Text("·").foregroundStyle(.tertiary)
                            }
                            Text(Theme.label(for: summary.status))
                                .lineLimit(1)
                                .foregroundStyle(summary.status == .needsApproval ? AnyShapeStyle(Theme.attention)
                                                 : summary.status == .error ? AnyShapeStyle(Theme.error)
                                                 : AnyShapeStyle(Theme.textSecondary))
                                .contentTransition(.opacity)
                            if let mode = summary.mode.flatMap(PermissionMode.init), mode != .manual {
                                Text("·").foregroundStyle(.tertiary)
                                Text(mode.short)
                                    .lineLimit(1)
                                    .layoutPriority(1)
                                    .foregroundStyle(mode == .bypassPermissions ? AnyShapeStyle(Theme.error) : AnyShapeStyle(Theme.textSecondary))
                                    .accessibilityLabel("\(mode.label) mode")
                            }
                            if let size = summary.size?.size {
                                Text("·").foregroundStyle(.tertiary)
                                Text(size.label)
                                    .lineLimit(1)
                                    .layoutPriority(1)
                                    .foregroundStyle(Theme.textSecondary)
                                    .accessibilityLabel("\(size.label) task")
                            }
                        }
                        .font(.caption2.weight(.medium))
                        .animation(Theme.Motion.snappy, value: summary.status)
                    }
                }
                .accessibilityElement(children: .combine)
            }
            #endif
            #if targetEnvironment(macCatalyst)
            ToolbarItemGroup(placement: .primaryAction) {
                if summary.cwd != nil {
                    Button { showChanges = true } label: {
                        Label("Changes", systemImage: "plusminus")
                    }
                    .help("View changes")
                }
                let others = AskAnother.agents(for: summary)
                if !others.isEmpty || connection.hasMultipleSessions {
                    Menu {
                        ForEach(others, id: \.self) { a in
                            Section(a.displayName) {
                                Button { _ = connection.sendPrompt(session: sessionId, text: AskAnother.secondOpinion(a)) } label: {
                                    Label("Second opinion", systemImage: "bubble.left.and.bubble.right")
                                }
                            }
                        }
                        if summary.cwd != nil {
                            Button { _ = connection.sendPrompt(session: sessionId, text: AskAnother.review(session: sessionId)) } label: {
                                Label("Review the changes", systemImage: "plusminus")
                            }
                        }
                        Section {
                            Button { showAskPeers = true } label: {
                                Label("In other repos…", systemImage: "folder.badge.person.crop")
                            }
                        }
                    } label: {
                        Label("Ask another agent", systemImage: "person.2")
                    }
                    .help("Ask another agent")
                }
                if connection.usage?.contains(where: { $0.agent == summary.agent }) == true {
                    Button { showUsage = true } label: {
                        Label("Usage", systemImage: "gauge.with.dots.needle.33percent")
                    }
                    .help("Usage limits")
                }
                Button { showBrief = true } label: {
                    Label("Goal brief", systemImage: "scope")
                }
                .help("Goal brief")
                if summary.hasLiveControls {
                    Button { showTerminal = true } label: {
                        Label("Terminal", systemImage: "terminal")
                    }
                    .help("Live terminal")
                }
            }
            #endif
            ToolbarItem(placement: Self.menuPlacement) {
                SessionActionsMenu(
                    sessionId: sessionId, summary: summary, briefLead: briefLead,
                    speaker: speaker, walk: walk,
                    renaming: $renaming, showModel: $showModel, showUsage: $showUsage,
                    showChanges: $showChanges, showFiles: $showFiles,
                    showOwnTerminal: $showOwnTerminal, showAskPeers: $showAskPeers,
                    showResume: $showResume, showBrief: $showBrief, giveGoal: $giveGoal,
                    goalBlocker: connection.goalBlocker(for: summary),
                    showTerminal: $showTerminal, confirmEnd: $confirmEnd,
                    startWalk: { startWalk(connection.timeline(for: sessionId), summary: summary) },
                    leave: { dismiss() }
                )
                .equatable()
            }
    }

    private func bottomBar(_ timeline: SessionTimeline, summary: SessionSummary?, permission: PermissionItem?,
                           followUp: FollowUpDraft?) -> some View {
        VStack(spacing: 0) {
            if connection.troubled && connection.state != .unauthorized {
                ConnectionPill()
                    .padding(8)
                    .frame(maxWidth: .infinity)
                    .background(Theme.canvas)
            }
            if summary == nil, connection.state == .connected {
                Text("This session is no longer shared.")
                    .font(.footnote).foregroundStyle(.secondary)
                    .frame(maxWidth: .infinity).padding(10).background(Theme.canvas)
            } else if let summary {
                HelperLinks(summary: summary)
                if let brief = connection.briefs[briefLead] {
                    GoalStrip(brief: brief) { showBrief = true }
                }
                if connection.teamModeSupported && (connection.claim(for: .session, itemId: sessionId) != nil || summary.status.needsUser) {
                    ClaimRowBar(
                        kind: .session,
                        itemId: sessionId,
                        itemTitle: summary.name ?? summary.repoName
                    ) {
                        showClaimSheet = true
                    }
                    .padding(.horizontal, Theme.Spacing.md)
                    .padding(.vertical, 6)
                    .frame(maxWidth: Theme.readingWidth + 2 * Theme.Spacing.md)
                    .frame(maxWidth: .infinity)
                    .background(Theme.canvas)
                    .conversationSheet(isPresented: $showClaimSheet) {
                        ClaimDetailSheet(
                            kind: .session,
                            itemId: sessionId,
                            itemTitle: summary.name ?? summary.repoName
                        )
                        .environment(connection)
                        .macSheet(width: 500, height: 560)
                    }
                }
                if let p = permission {
                    Group {
                        if p.isQuestion {
                            QuestionCard(item: p, sessionId: sessionId, pinned: true)
                        } else if p.isTerminalWait {
                            TerminalWaitingCard(item: p, sessionId: sessionId, agent: summary.agent)
                        } else {
                            PermissionCard(item: p, title: displayTitle(p.tool, cwd: summary.cwd), sessionId: sessionId, cwd: summary.cwd, pinned: true)
                        }
                    }
                        // A new request is a new card: "sending" mustn't carry over.
                        .id(p.request)
                        // The full card (diff, always-allow) in either look.
                        .environment(\.terminalLook, false)
                        .frame(maxWidth: 560)
                        .padding(.horizontal, Theme.Spacing.md).padding(.top, Theme.Spacing.sm).padding(.bottom, Theme.Spacing.xs)
                        .frame(maxWidth: .infinity)
                        .background(Theme.band)
                        .transition(.move(edge: .bottom).combined(with: .opacity))
                }
                // Just approved the same kind of thing many times: offer to always allow it.
                if let pending = connection.allowSuggestion(for: sessionId) {
                    AllowSuggestionCard(connection: connection, pending: pending)
                        .id(pending.suggestion.identity)
                        .frame(maxWidth: 560)
                        .padding(.horizontal, Theme.Spacing.md).padding(.top, Theme.Spacing.xs).padding(.bottom, Theme.Spacing.xs)
                        .frame(maxWidth: .infinity)
                        .background(Theme.canvas)
                        .transition(.move(edge: .bottom).combined(with: .opacity))
                }
                if let walk, walk.isOn, summary.acceptsPrompts {
                    WalkBanner(walk: walk)
                }
                if summary.acceptsPrompts {
                    Composer(sessionId: sessionId, status: summary.status, agent: summary.agent.displayName, agentKind: summary.agent,
                             folder: summary.cwd,
                             checkoutActivity: summary.checkoutActivity,
                             walk: walk, voiceControls: voiceControls,
                             canStop: summary.hasLiveControls,
                             usage: connection.usage?.first { $0.agent == summary.agent },
                             model: summary.hasLiveControls && summary.status != .done
                                 ? ModelText.current(summary, in: connection.models[sessionId] ?? []) : nil,
                             chooseModel: { showModel = true },
                             prefill: $composerPrefill, drafts: drafts, recallEditorID: recallEditorID,
                             followUp: followUp, followUpTimeline: timeline,
                             focusBlocked: composerBlocked, focusGeneration: composerFocusGeneration, previousAgent: agentAction(-1), nextAgent: agentAction(1),
                             agentTargets: [agentTarget(-1) ?? "", agentTarget(1) ?? ""])
                        // Redrawn only when what it shows changes: not for every event of
                        // the session (its text is its own; see `Composer.==`).
                        .equatable()
                        .onChange(of: speaker.autoRead) { _, on in
                            // Turning it on reads the latest reply, so you hear where things are.
                            if on, let r = latestReply(timeline) { speaker.speak(r.text, id: r.id, agent: summary.agent) }
                        }
                } else {
                    if let followUp {
                        FollowUpPreview(draft: followUp, discard: { drafts.saveFollowUp(nil, for: sessionId) })
                            .padding(.horizontal, Theme.Spacing.md)
                    }
                    VStack(alignment: .leading, spacing: 6) {
                        HStack {
                            Label("Read-only", systemImage: "eye")
                            Spacer()
                            Button(showReadOnlyHelp ? "Hide" : "How to reply from here") {
                                withAnimation(.snappy) { showReadOnlyHelp.toggle() }
                            }
                            .buttonStyle(.borderless)
                        }
                        if showReadOnlyHelp {
                            Text("This \(summary.agent.displayName) session wasn't started through Styrman. Run `styr setup` on the Mac, then start it again in a new terminal tab.")
                                .foregroundStyle(.secondary)
                                .transition(.opacity)
                        }
                    }
                    .font(.footnote).foregroundStyle(.secondary)
                    .padding(.horizontal, 14).padding(.vertical, 10)
                    .frame(maxWidth: .infinity, alignment: .leading).background(Theme.canvas)
                    .agentKeyboardCommands(key: [sessionId, composerBlocked ? "blocked" : "",
                                                 agentTarget(-1) ?? "", agentTarget(1) ?? ""]) {
                        AgentKeyboardCommands(plain: false, previous: composerBlocked ? nil : agentAction(-1),
                                              next: composerBlocked ? nil : agentAction(1))
                    }
                }
            }
        }
    }
}

/// Reports how many rows the conversation gained (in the current look). It is the
/// only reader of the row lists besides `ConversationRows`, so the session view's
/// body doesn't depend on them.
private struct RowGrowthWatcher: View {
    let timeline: SessionTimeline
    let textFirst: Bool
    let status: SessionStatus?
    let grew: (Int) -> Void

    private struct Rows: Equatable {
        let count: Int
        let before: UInt64?
    }

    var body: some View {
        Color.clear.frame(width: 0, height: 0)
            .onChange(of: Rows(count: ConversationRows.rowCount(timeline, textFirst: textFirst, status: status),
                               before: timeline.historyBefore)) { old, new in
                if old.before == new.before, new.count > old.count { grew(new.count - old.count) }
            }
    }
}

/// The conversation's rows. Compared by value (see `messages`): what it shows comes
/// from the timeline it observes and these inputs, so a redraw of the session view
/// for anything else (a keystroke's draft, a status line, another session) skips it.
struct ConversationRows: View, Equatable {
    @Environment(DaemonConnection.self) private var connection
    let timeline: SessionTimeline
    let sessionId: String
    let agent: AgentKind
    let status: SessionStatus?
    let cwd: String?
    let latestReplyId: String?
    let textFirst: Bool
    let terminalLook: Bool
    /// How many of the latest rows to draw.
    let shown: Int
    var role: String? = nil
    var quoteDrafts: ComposerDrafts? = nil
    var recallEditorID: UUID? = nil
    var followUpReplyId: String? = nil
    var terminalMenuOpen = false
    var terminalCanTypeNow = false
    /// "Show earlier": the row on top now, to keep in place.
    let showEarlier: (String?) -> Void

    /// How many rows it has in this look: what "Show earlier" and `shown` count.
    static func rowCount(_ timeline: SessionTimeline, textFirst: Bool, status: SessionStatus?) -> Int {
        let busy = status == .working || status == .needsApproval
        return textFirst ? timeline.textRows(working: busy).count : timeline.conversationHistory.rows.count
    }

    struct Anchor {
        let id: String
        let calls: [String]
    }

    static func anchors(_ timeline: SessionTimeline, textFirst: Bool, status: SessionStatus?, shown: Int) -> [Anchor] {
        if textFirst {
            return timeline.textRows(working: status == .working || status == .needsApproval).suffix(shown).map { row in
                let calls: [String] = if case .work(_, let items) = row {
                    items.compactMap { if case .tool(_, let tool) = $0 { tool.call } else { nil } }
                } else { [] }
                return Anchor(id: row.id, calls: calls)
            }
        }
        return timeline.conversationHistory.rows.suffix(shown).map { row in
            let calls = if case .tools(_, let items) = row { items.map(\.call) } else { [String]() }
            return Anchor(id: row.id, calls: calls)
        }
    }

    static func findAnchor(_ previous: [Anchor], timeline: SessionTimeline,
                           textFirst: Bool, status: SessionStatus?, shown: Int) -> String? {
        let available = anchors(timeline, textFirst: textFirst, status: status, shown: shown)
        for anchor in previous {
            if available.contains(where: { $0.id == anchor.id }) { return anchor.id }
            // A tool group can gain an earlier member and take that member's ID.
            if let call = anchor.calls.first(where: { !$0.isEmpty }),
               let row = available.first(where: { $0.calls.contains(call) }) { return row.id }
        }
        return nil
    }

    nonisolated static func == (a: Self, b: Self) -> Bool {
        a.timeline === b.timeline && a.sessionId == b.sessionId && a.agent == b.agent && a.status == b.status
            && a.cwd == b.cwd && a.latestReplyId == b.latestReplyId && a.textFirst == b.textFirst
            && a.terminalLook == b.terminalLook && a.shown == b.shown && a.role == b.role && a.quoteDrafts === b.quoteDrafts
            && a.followUpReplyId == b.followUpReplyId && a.recallEditorID == b.recallEditorID
            && a.terminalMenuOpen == b.terminalMenuOpen && a.terminalCanTypeNow == b.terminalCanTypeNow
    }

    var body: some View {
        // Plain, not lazy, in both looks: a lazy stack anchored to the bottom left the
        // scroll position past the content after rows expanded (a blank screen).
        let busy = status == .working || status == .needsApproval
        let history = timeline.conversationHistory
        let textRows = textFirst ? timeline.textRows(working: busy) : nil
        let rows: [DisplayRow] = textRows == nil ? history.rows : []
        let count = textRows?.count ?? rows.count
        VStack(alignment: .leading, spacing: spacing) {
            HistoryIncompleteHint(timeline: timeline)
            if count > 0 || timeline.historyBefore != nil {
                recordedRows(history, textRows: textRows, rows: rows, count: count,
                             latest: busy ? nil : latestReplyId)
                    .fixedSize(horizontal: false, vertical: true)
            }
            ForEach(timeline.pending) { p in
                let canType = connection.state == .connected && connection.typeNowSupported
                    && terminalCanTypeNow && timeline.isLive
                PendingPromptRow(prompt: p, retry: connection.state == .connected
                                 ? { connection.retryPrompt(session: sessionId, p.id) } : nil,
                                 recall: connection.state == .connected && connection.promptRecallSupported && timeline.isLive && p.canRecall
                                 ? recallEditorID.map { editor in
                                     { connection.recallPrompt(session: sessionId, p.id, editorID: editor) }
                                 } : nil,
                                 agent: agent,
                                 menuOpen: terminalMenuOpen,
                                 questionOpen: timeline.openPermissions.contains { $0.isQuestion },
                                 typeNow: canType ? { confirmed in
                                     connection.typePromptNow(session: sessionId, id: p.id, confirmedMenu: confirmed)
                                 } : nil) {
                    connection.dismissPending(session: sessionId, p.id)
                }
            }
            if timeline.isLive && !timeline.hasContent && timeline.pending.isEmpty && history.liveReply == nil {
                VStack(spacing: 6) {
                    Image(systemName: "ellipsis.bubble").font(.title2).foregroundStyle(.tertiary)
                    Text("Nothing yet").font(.headline)
                    Text("Prompts, tool calls and replies show up here as they happen.")
                        .font(.footnote).foregroundStyle(.secondary).multilineTextAlignment(.center)
                }
                .frame(maxWidth: .infinity).padding(.top, 40)
            }
            ConversationWorkingFooter(timeline: timeline, agent: agent, cwd: cwd, working: status == .working)
            Color.clear.frame(height: 1).id("bottom")
        }
    }

    private var spacing: CGFloat { terminalLook ? 5 : 12 }

    /// Live text has a slot in the same list and keeps that identity on confirmation.
    private func recordedRows(_ history: SessionTimeline.ConversationHistory, textRows: [TextRow]?,
                              rows: [DisplayRow], count: Int, latest: String?) -> some View {
        VStack(alignment: .leading, spacing: spacing) {
            if count > shown || timeline.historyBefore != nil {
                Button("Show earlier") {
                    showEarlier(textRows?.suffix(shown).first?.id ?? rows.suffix(shown).first?.id)
                }
                    .disabled(count <= shown && (!timeline.isLive || timeline.loadingEarlier))
                    .font(.footnote.weight(.medium))
                    .frame(maxWidth: .infinity)
                    .padding(.vertical, 4)
            }
            if let textRows {
                let lastWork = textRows.last { if case .work = $0 { true } else { false } }?.id
                let visible = textRows.indices.suffix(shown).map { (index: $0, row: textRows[$0]) }
                ForEach(visible, id: \.row.id) { index, row in
                    switch row {
                    case .item(let item):
                        recordedItem(item, history: history, latest: latest)
                    case .work(let id, let items):
                        WorkLine(items: items, cwd: cwd, sessionId: sessionId, agent: agent,
                                 duration: TextRow.turnDuration(at: index, in: textRows),
                                 turnSeq: TextRow.turnSeq(at: index, in: textRows),
                                 running: status == .working && id == lastWork).equatable()
                            .modifier(OnScreenItem(session: sessionId, ids: items.map(\.id))).id(id)
                    }
                }
            }
            ForEach(rows.suffix(shown)) { row in
                switch row {
                case .item(let item):
                    recordedItem(item, history: history, latest: latest)
                case .tools(let id, let tools) where terminalLook:
                    // A terminal shows every call, not a summary of the run.
                    LazyVStack(alignment: .leading, spacing: 4) {
                        ForEach(tools, id: \.call) {
                            TerminalToolRow(item: $0, cwd: cwd, agent: agent)
                                .modifier(OnScreenItem(session: sessionId, ids: [$0.call]))
                        }
                    }
                    .id(id)
                case .tools(let id, let tools):
                    StepsRow(tools: tools, cwd: cwd).equatable()
                        .modifier(OnScreenItem(session: sessionId, ids: tools.map(\.call))).id(id)
                }
            }
        }
    }

    private func recordedItem(_ item: TimelineItem, history: SessionTimeline.ConversationHistory,
                              latest: String?) -> some View {
        let isNotice = if case .notice = item { true } else { false }
        let recordedID = history.recordedIDs[item.id] ?? item.id
        return TimelineRow(item: item, cwd: cwd, sessionId: sessionId, agent: agent, role: role,
                           latestReplyId: recordedID == latest ? latest : nil,
                           openAsks: isNotice ? history.openAsks : [], exchanges: isNotice ? history.exchanges : [],
                           quoteDrafts: quoteDrafts, followUpReady: recordedID == followUpReplyId,
                           recordedID: history.recordedIDs[item.id], liveReply: history.liveReply.flatMap { $0.id == item.id ? $0 : nil })
            .equatable()
            .modifier(OnScreenItem(session: sessionId, ids: [recordedID])).id(item.id)
    }
}

/// `cd <session folder> && cargo test` → `cargo test`: agents often start each command
/// by going to the folder they're already in, which hides the part that matters. A
/// `cd` anywhere else stays: it matters (above all when approving).
func withoutCd(_ cmd: String, cwd: String?) -> String {
    guard let cwd, !cwd.isEmpty else { return cmd }
    let t = cmd.trimmingCharacters(in: .whitespaces)
    let home = cwd.hasSuffix("/") ? String(cwd.dropLast()) : cwd
    for form in [home, "\"\(home)\"", "'\(home)'", home + "/"] {
        for sep in [" && ", "; "] {
            let prefix = "cd \(form)\(sep)"
            if t.hasPrefix(prefix) {
                let rest = String(t.dropFirst(prefix.count)).trimmingCharacters(in: .whitespaces)
                return rest.isEmpty ? cmd : rest
            }
        }
    }
    return cmd
}

/// How a tool call reads in the timeline: the bare command for shell tools, paths
/// relative to the session's folder for everything else.
func displayTitle(_ tool: ToolInfo, cwd: String?) -> String {
    if tool.kind == .execute, let cmd = tool.input["command"]?.string {
        return withoutCd(cmd, cwd: cwd)
    }
    guard let cwd, !cwd.isEmpty else { return tool.title }
    let prefix = cwd.hasSuffix("/") ? cwd : cwd + "/"
    return tool.title.replacingOccurrences(of: prefix, with: "")
}

struct TimelineRow: View, Equatable {
    let item: TimelineItem
    var cwd: String? = nil
    var sessionId: String = ""
    var agent: AgentKind = .unknown
    var role: String? = nil
    var latestReplyId: String? = nil
    /// Asks to other agents still waiting for their reply (notice ids).
    var openAsks: Set<String> = []
    /// Asks and their replies, paired.
    var exchanges: [PeerExchange] = []
    var quoteDrafts: ComposerDrafts? = nil
    var followUpReady = false
    var recordedID: String? = nil
    var liveReply: SessionTimeline.LiveReply? = nil
    @Environment(\.terminalLook) private var terminal
    /// Optional: the steps sheet ("Running") draws these rows too, without it.
    @Environment(Machines.self) private var machines: Machines?

    nonisolated static func == (a: Self, b: Self) -> Bool {
        guard a.item == b.item, a.cwd == b.cwd, a.sessionId == b.sessionId, a.agent == b.agent, a.role == b.role,
              a.latestReplyId == b.latestReplyId, a.openAsks == b.openAsks, a.exchanges == b.exchanges,
              a.quoteDrafts === b.quoteDrafts, a.followUpReady == b.followUpReady,
              a.recordedID == b.recordedID, a.liveReply === b.liveReply else { return false }
        // PermissionItem equality tracks request identity, open/closed state and decision.
        // A rendered row also needs the tool details, answers and resolution.
        if case .permission(_, let x) = a.item, case .permission(_, let y) = b.item {
            return x.tool == y.tool && x.reason == y.reason && x.options == y.options
                && x.expiresAt == y.expiresAt && x.requestedAt == y.requestedAt
                && x.resolution?.outcome == y.resolution?.outcome && x.resolution?.by == y.resolution?.by
        }
        return true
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
        case .divider(_, let text, let at):
            HStack(spacing: 8) {
                line
                Text("\(text) · \(at.formatted(date: .omitted, time: .shortened))")
                    .font(.caption2).foregroundStyle(.tertiary).lineLimit(1)
                line
            }
            .padding(.vertical, 2)
        case .user(_, let text, _, _, let readAt) where AgentMessage(text) != nil:
            VStack(alignment: .leading, spacing: 3) {
                AgentMessageRow(message: AgentMessage(text)!)
                if let readAt { PromptReadReceipt(at: readAt) }
            }
        case .user(_, let raw, let fromPhone, let at, let readAt) where terminal:
            let parts = AttachedFiles.split(raw)
            VStack(alignment: .leading, spacing: 3) {
                TerminalTurn(at: at)
                TerminalUserRow(text: parts?.text ?? raw, files: parts?.files, fromPhone: fromPhone, agent: agent)
                if let readAt { PromptReadReceipt(at: readAt) }
            }
        case .user(_, let raw, let fromPhone, _, let readAt):
            let parts = AttachedFiles.split(raw)
            let text = parts?.text ?? raw
            HStack {
                Spacer(minLength: 48)
                VStack(alignment: .trailing, spacing: 4) {
                    if let files = parts?.files, !files.isEmpty { AttachedFilesRow(files: files) }
                    if ReviewMessage.isReview(text) {
                        // A review from the Changes sheet: Markdown, with its quoted lines.
                        ReplyText(raw: text, selectable: true, ownPrompt: true)
                            .padding(.horizontal, 14).padding(.vertical, 9)
                            .background(Theme.bubble, in: RoundedRectangle(cornerRadius: Theme.Radius.card, style: .continuous))
                            .codeOutline()
                    } else if !text.isEmpty {
                        Text(Theme.selected.promptPrefix + text).textSelection(.enabled)
                            .foregroundStyle(Theme.ownMessage)
                            .padding(.horizontal, 14).padding(.vertical, 9)
                            .background(Theme.bubble, in: RoundedRectangle(cornerRadius: Theme.Radius.card, style: .continuous))
                            .codeOutline()
                    }
                    if fromPhone {
                        Image(systemName: "iphone").font(.caption2).foregroundStyle(.tertiary)
                            .accessibilityLabel("From this phone")
                    }
                    if let readAt { PromptReadReceipt(at: readAt) }
                }
            }
        case .assistant(let id, let text, _) where terminal:
            let replyID = recordedID ?? id
            TerminalReplyRow(id: replyID, raw: text, agent: agent, isLatest: replyID == latestReplyId,
                             quoteDrafts: quoteDrafts, followUpReady: followUpReady, liveReply: liveReply)
                .environment(\.replySessionId, sessionId)
        case .assistant(let id, let text, _):
            let replyID = recordedID ?? id
            ReplyView(id: replyID, raw: text, agent: agent, isLatest: replyID == latestReplyId, sessionId: sessionId,
                      quoteDrafts: quoteDrafts, followUpReady: followUpReady, liveReply: liveReply)
        case .reasoning(_, let notes):
            ReasoningRow(notes: notes).equatable()
        case .tool(_, let tool) where terminal:
            TerminalToolRow(item: tool, cwd: cwd, agent: agent)
        case .tool(_, let tool):
            // Runs of tool calls sit close together (the list's spacing is 12).
            ToolCallRow(item: tool, title: displayTitle(tool.tool, cwd: cwd))
                .padding(.vertical, -4)
        case .permission(_, let p) where p.isQuestion && !p.isOpen:
            QuestionCard(item: p, sessionId: sessionId)
        case .permission(_, let p) where p.isTerminalWait && !p.isOpen:
            TerminalWaitingCard(item: p, sessionId: sessionId, agent: agent)
        case .permission(_, let p) where p.isOpen:
            // The card itself is pinned above the message box.
            Label("Waiting for your answer below", systemImage: "hand.raised.fill")
                .font(.caption.weight(.medium)).foregroundStyle(Theme.attention)
                .frame(maxWidth: .infinity, alignment: .leading)
                .padding(.horizontal, 10).padding(.vertical, 6)
                .background(Theme.attention.opacity(0.10), in: RoundedRectangle(cornerRadius: Theme.Radius.control, style: .continuous))
        case .permission(_, let p):
            PermissionCard(item: p, title: displayTitle(p.tool, cwd: cwd), sessionId: sessionId, cwd: cwd)
        case .plan(_, let entries):
            PlanCard(entries: entries)
        case .notice(let id, _, _, _) where exchanges.contains { $0.id == id }:
            ExchangeCard(exchange: exchanges.first { $0.id == id }!, asker: agent, sessionId: sessionId,
                         thread: exchanges)
        case .notice(let id, let text, _, _) where PeerNote(text) != nil:
            PeerCard(note: PeerNote(text)!, asker: agent, sessionId: sessionId, waiting: openAsks.contains(id))
        case .file(_, let f):
            SharedFileRow(file: f, sessionId: sessionId)
        case .checks(_, let brief):
            ChecksRow(brief: brief, sessionId: sessionId)
        case .goalReport(_, let card):
            GoalReportCard(item: card, sessionId: sessionId, agent: agent)
        case .notice(_, let text, _, _) where ContinuationLink(text) != nil:
            if let link = ContinuationLink(text) {
                Button { machines?.open(session: link.session) } label: {
                    Label(link.label, systemImage: "arrow.right.arrow.left")
                        .font(.footnote.weight(.semibold))
                        .frame(maxWidth: .infinity)
                        .padding(.vertical, 8)
                }
                .buttonStyle(.bordered)
            }
        case .notice(_, let text, let warning, _):
            // Another agent's reply quoted here is Markdown: bold as bold, not `**`.
            Label { Text(ReplyText.inline(text)) } icon: { Image(systemName: warning ? "exclamationmark.triangle" : "bell") }
                .font(.footnote).foregroundStyle(warning ? AnyShapeStyle(Theme.warning) : AnyShapeStyle(.secondary))
        }
    }

    private var line: some View { Rectangle().fill(.quaternary).frame(height: 1) }


}

/// Play / stop reading one reply.
/// An agent's reply with actions underneath for copying, reading aloud, and quoting on iPhone.
/// While it's being read, a bar in the agent's colour marks it.
struct ReplyView: View {
    let id: String
    let raw: String
    let agent: AgentKind
    var isLatest = true
    var sessionId: String = ""
    var quoteDrafts: ComposerDrafts? = nil
    var followUpReady = false
    var liveReply: SessionTimeline.LiveReply? = nil
    @Environment(DaemonConnection.self) private var connection: DaemonConnection?
    @Environment(\.replySessionId) private var envSessionId
    @State private var speaker = Speaker.shared
    @State private var copied = false
    @State private var pickedFor: String? = nil
    @State private var chosenStep: String? = nil
    @Environment(\.terminalLook) private var terminal
    @Environment(\.codeAgentTint) private var codeAgentTint

    var body: some View {
        let playing = liveReply == nil && speaker.speakingId == id
        let tint = Theme.color(for: agent)
        let raw = liveReply?.text ?? self.raw
        let parsed = NextSteps.split(raw)
        // Copy and speech keep the full text; the list of choices is shown once, as buttons.
        let displayText = (!parsed.steps.isEmpty && !parsed.body.isEmpty) ? parsed.body : raw
        let sid = sessionId.isEmpty ? envSessionId : sessionId
        // Only a reply that can show action buttons needs the session summary.
        // Observing it in every reply redrew older replies on every status update.
        let showSteps: Bool = if isLatest, !parsed.steps.isEmpty, pickedFor != raw,
                                 !sid.isEmpty, let summary = connection?.session(sid) {
            summary.status != .working && summary.acceptsPrompts
        } else {
            false
        }

        // A reply that is only a Next list: just the buttons while they're offered.
        let shown = liveReply == nil
            ? NextSteps.shownText(raw: raw, buttonsShown: showSteps, chosen: chosenStep)
            : displayText
        VStack(alignment: .leading, spacing: 6) {
            if let shown {
                ReplyText(raw: shown, selectable: true, sessionReply: true,
                          codeAgentTint: codeAgentTint, onQuote: quoteDrafts.map { drafts in
                              { drafts.stageQuote($0, for: sid) }
                          })
                .allowsHitTesting(liveReply == nil)
                .accessibilityHint(liveReply == nil ? "" : "\(agent.displayName) is writing")
            }
            if liveReply == nil {
                // Under every reply, as in the Claude app (a long-press selects text).
                HStack(spacing: 2) {
                    ActionIcon(
                        symbol: copied ? "checkmark" : "doc.on.doc",
                        label: copied ? "Copied" : "Copy",
                        tint: copied ? tint : .secondary
                    ) {
                        UIPasteboard.general.string = raw
                        copied = true
                        Task { try? await Task.sleep(for: .seconds(1.5)); copied = false }
                    }
                    ActionIcon(
                        symbol: playing ? "stop.fill" : "speaker.wave.2",
                        label: playing ? "Stop reading" : "Read aloud",
                        tint: playing ? tint : .secondary,
                        animating: playing
                    ) {
                        speaker.toggle(raw, id: id, agent: agent)
                    }
                    #if os(iOS) && !targetEnvironment(macCatalyst)
                    if let quoteDrafts {
                        ActionIcon(symbol: "quote.opening", label: "Quote", tint: .secondary) {
                            quoteDrafts.stageQuote(ReplyText.quoteText(displayText, terminal: terminal), for: sid)
                        }
                    }
                    #endif
                }
                .padding(.leading, -8)

                if followUpReady {
                    Label("Follow-up ready", systemImage: "text.bubble")
                        .font(.caption2.weight(.medium))
                        .foregroundStyle(.secondary)
                        .padding(.horizontal, 8)
                        .padding(.vertical, 4)
                        .background(.quaternary.opacity(0.5), in: Capsule())
                }

                if showSteps {
                    NextStepsBar(steps: parsed.steps, agent: agent) { step in
                        if let connection, !sid.isEmpty, connection.sendPrompt(session: sid, text: step) {
                            withAnimation(.snappy(duration: 0.2)) { pickedFor = raw; chosenStep = step }
                        }
                    }
                    .padding(.top, 2)
                    .transition(.opacity)
                }
            }
        }
        .padding(.leading, playing ? 12 : 0)
        // An edge in the agent's colour while it's read aloud.
        .overlay(alignment: .leading) {
            if playing { Capsule().fill(tint).frame(width: 4).padding(.vertical, 2) }
        }
        .animation(.easeOut(duration: 0.2), value: playing)
        // A tap when it starts; none when it ends (a lone haptic tick sounds like a click).
        .sensoryFeedback(.selection, trigger: playing) { _, now in now }
    }
}

/// A read-only UITextView: drag the handles to select, then Copy / Look Up / Share.
struct SelectableText: UIViewRepresentable {
    let text: AttributedString
    var theme = Theme.selected

    func makeUIView(context: Context) -> UITextView {
        let v = UITextView()
        v.isEditable = false
        v.isSelectable = true
        v.backgroundColor = .clear
        v.adjustsFontForContentSizeCategory = true
        v.textContainerInset = UIEdgeInsets(top: 16, left: 12, bottom: 32, right: 12)
        v.dataDetectorTypes = [.link]
        v.attributedText = Self.render(text, theme: theme)
        return v
    }

    func updateUIView(_ v: UITextView, context: Context) {
        let rendered = Self.render(text, theme: theme)
        if v.attributedText != rendered { v.attributedText = rendered }
    }

    /// Markdown's inline styles (bold, italic, code, links) as UIKit attributes.
    static func render(_ text: AttributedString, replyFont: ReplyFont = .defaultValue,
                       terminalSize: TerminalLook.Size? = nil, theme: AppTheme = .defaultValue,
                       ownPrompt: Bool = false, codeAgentTint: Color? = nil,
                       typeSize: DynamicTypeSize? = nil) -> NSAttributedString {
        let body = terminalSize?.uiFont(typeSize: typeSize) ?? replyFont.uiFont(in: theme, typeSize: typeSize)
        let textColor = (ownPrompt ? Theme.Palette.ownMessage : Theme.Palette.textPrimary).color(in: theme)
        let proseTint = theme.isCode && !ownPrompt ? codeAgentTint : nil
        let baseColor = UIColor(textColor)
        let proseColor = proseTint.map { UIColor(Theme.agentHint(textColor, $0, by: Theme.codeProseTint)) } ?? baseColor
        let codeFill = Theme.Palette.codeFill.color(in: theme)
        let para = NSMutableParagraphStyle()
        para.lineSpacing = terminalSize == nil ? 3 : 0
        let out = NSMutableAttributedString()
        for run in text.runs {
            let piece = String(text[run.range].characters)
            var font = body
            let intent = run.inlinePresentationIntent ?? []
            if intent.contains(.code) {
                font = UIFont.monospacedSystemFont(ofSize: body.pointSize * (terminalSize == nil ? 0.9 : 1), weight: .regular)
            } else {
                var traits: UIFontDescriptor.SymbolicTraits = []
                if intent.contains(.stronglyEmphasized) { traits.insert(.traitBold) }
                if intent.contains(.emphasized) { traits.insert(.traitItalic) }
                if !traits.isEmpty, let d = body.fontDescriptor.withSymbolicTraits(traits) {
                    font = UIFont(descriptor: d, size: 0)
                }
            }
            let color = intent.contains(.code) || run.link != nil ? baseColor : proseColor
            var attrs: [NSAttributedString.Key: Any] = [.font: font, .foregroundColor: color,
                                                         .paragraphStyle: para]
            if terminalSize == nil, intent.contains(.code) { attrs[.backgroundColor] = UIColor(codeFill) }
            if let link = run.link {
                attrs[.link] = link
                // A file it names: underlined, so it reads as something to tap.
                if link.scheme == FileMention.scheme { attrs[.underlineStyle] = NSUnderlineStyle.single.rawValue }
            }
            out.append(NSAttributedString(string: piece, attributes: attrs))
        }
        return out
    }
}

/// A small icon button with a comfortable tap target.
struct ActionIcon: View {
    let symbol: String
    let label: String
    let tint: Color
    var animating = false
    let action: () -> Void

    var body: some View {
        Button(action: action) {
            Image(systemName: symbol)
                .font(.footnote.weight(.medium))
                .foregroundStyle(tint)
                .symbolEffect(.variableColor.iterative, isActive: animating)
                .contentTransition(.symbolEffect(.replace))
                .frame(width: 32, height: 28)
                .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .macHoverHighlight(cornerRadius: 6)
        .accessibilityLabel(label)
    }
}

struct ToolCallRow: View {
    let item: ToolItem
    let title: String
    /// Inside a run's card: no background of its own.
    var bare = false
    @State private var showDetail = false

    var body: some View {
        Button {
            showDetail = true
        } label: {
            // Compact: one line, small type. Tap for the full command and output.
            HStack(alignment: .center, spacing: 6) {
                Image(systemName: Theme.symbol(for: item.tool.kind))
                    .font(.caption)
                    .foregroundStyle(.secondary).frame(width: 14)
                // Claude says what a command is for ("Run the parser tests"): plainer
                // than the command (still in the details).
                let described = item.tool.kind == .execute ? item.tool.input["description"]?.string : nil
                Text(described ?? title)
                    .font(item.tool.kind == .execute && described == nil
                          ? .system(.caption, design: .monospaced) : .footnote)
                    .foregroundStyle(.secondary)
                    .lineLimit(1)
                    .truncationMode(.tail)
                Spacer(minLength: 4)
                if item.tool.kind == .edit, let diffs = FileDiff.from(item.tool) { DiffCounts(diffs: diffs) }
                statusIcon
            }
            .padding(.horizontal, 10).padding(.vertical, bare ? 7 : 6)
            .frame(maxWidth: .infinity, alignment: .leading)
            .background(bare ? AnyShapeStyle(Color.clear) : AnyShapeStyle(Theme.surface), in: Self.shape)
            .contentShape(Self.shape)
        }
        .buttonStyle(.plain)
        .accessibilityHint("Shows the full command and its output")
        // Output opens in a sheet: expanding rows inline inside a bottom-anchored
        // LazyVStack made SwiftUI lose its scroll position (blank screen).
        .conversationSheet(isPresented: $showDetail) { ToolDetailView(item: item, title: title) }
    }

    /// Classic: 8, circular corners. A look with tokens: its control radius, continuous.
    private static var shape: RoundedRectangle {
        if let tokens = Theme.tokens { return RoundedRectangle(cornerRadius: tokens.radii.control, style: .continuous) }
        return RoundedRectangle(cornerRadius: 8)
    }

    @ViewBuilder private var statusIcon: some View {
        switch item.status {
        case .pending, .running: ProgressView().controlSize(.mini)
        case .completed: Image(systemName: "checkmark").foregroundStyle(Theme.stepDone).font(.caption2.bold())
        case .failed: Image(systemName: "xmark").foregroundStyle(Theme.stepFailed).font(.caption2.bold())
        }
    }
}

struct PermissionCard: View {
    @Environment(\.terminalLook) private var terminal
    @Environment(\.terminalFont) private var terminalFont
    @State private var showTerminalDetails = false
    @FocusState private var terminalPromptFocused: Bool
    @Environment(DaemonConnection.self) private var connection
    let item: PermissionItem
    let title: String
    let sessionId: String
    var cwd: String? = nil
    /// Pinned above the message box: tighter, so the conversation stays visible.
    var pinned = false
    /// Inside another card (e.g. InboxCard): omit the outer card chrome to avoid double-framing.
    var embedded = false
    /// The Inbox's saved views move on once an answer has gone out from here.
    var onAnswered: (() -> Void)? = nil
    @State private var sent: String?
    @State private var showAll = false
    @State private var fullHeight: CGFloat = 0
    @State private var shownHeight: CGFloat = 0
    @State private var showWorkspaceRule = false
    @State private var workspaceRuleSaved = false

    private func titleText(limit: Int?) -> some View {
        Text(title)
            .font(item.tool.kind == .execute ? .system(.footnote, design: .monospaced) : .callout.weight(.medium))
            .lineLimit(limit)
    }

    private var canAnswer: Bool {
        connection.state == .connected && connection.existingTimeline(for: sessionId)?.isLive == true
    }

    /// "Would you like to run the following command?" says nothing the card doesn't.
    private var reason: String? {
        guard let r = item.reason, !r.hasPrefix("Would you like to") else { return nil }
        return r
    }

    /// "Always for this repo": the always-allow rule the Mac would make for this
    /// request (none for risky commands, deletes, or outside personal mode).
    private var repoRule: AlwaysRuleOffer? {
        guard !item.tool.isGoalReserveApproval,
              item.options.contains(where: { $0.kind == .allowOnce }) else { return nil }
        return connection.alwaysOffer(for: item.request)?.rule
    }

    /// Allow this request once as the plain button does; the Mac makes the rule
    /// once it has accepted the answer.
    private func allowAlwaysHere(_ rule: AlwaysRuleOffer) {
        guard let allow = item.options.first(where: { $0.kind == .allowOnce }) else { return }
        sendOption(allow, always: true)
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
        if terminal {
            VStack(alignment: .leading, spacing: 4) {
                CommandComparisonLine(item: item)
                Text("? Allow: " + title).foregroundStyle(Theme.attention).textSelection(.enabled)
                if let reason { Text(reason).foregroundStyle(Theme.textSecondary) }
                if !item.isOpen {
                    if let decision = item.decision {
                        PermissionDecisionLine(decision: decision, warning: item.isDenied)
                    } else {
                        Text(item.resolutionText ?? "").foregroundStyle(Theme.textSecondary)
                    }
                } else if connection.isApproverOnlyForCurrentUser(tool: item.tool, cwd: cwd) {
                    Text("Waiting for an approver").foregroundStyle(Theme.textSecondary)
                } else {
                    let approve = item.options.first { $0.kind == .allowOnce }
                    let deny = item.options.first { $0.kind == .rejectOnce }
                    HStack(spacing: 12) {
                        if let approve {
                            Button(Theme.selected.approvalLabel(AppTheme.promptLabel("[y] approve"), allow: true)) { sendOption(approve) }
                                .lookPromptButton(.allow)
                                .disabled(!canAnswer || sent != nil)
                        }
                        if let deny {
                            Button(Theme.selected.approvalLabel(AppTheme.promptLabel("[n] deny"), allow: false)) { sendOption(deny) }
                                .lookPromptButton(.deny)
                                .disabled(!canAnswer || sent != nil)
                        }
                        Button(AppTheme.promptLabel("[o] open")) { showTerminalDetails = true }
                            .lookPromptButton(.other)
                        if sent != nil { Text("Sending…").foregroundStyle(Theme.textSecondary) }
                    }
                    .buttonStyle(.plain)
                    .foregroundStyle(Theme.textPrimary)
                    .focusable()
                    .focused($terminalPromptFocused)
                    .onKeyPress("y") {
                        guard canAnswer, sent == nil, let approve else { return .ignored }
                        sendOption(approve)
                        return .handled
                    }
                    .onKeyPress("n") {
                        guard canAnswer, sent == nil, let deny else { return .ignored }
                        sendOption(deny)
                        return .handled
                    }
                    .onKeyPress("o") {
                        showTerminalDetails = true
                        return .handled
                    }
                    .accessibilityHint("Focus this prompt to use y, n or o on a keyboard")
                    if !canAnswer { Text("Waiting for connection…").foregroundStyle(Theme.textSecondary) }
                }
                if item.isOpen, let decision = item.decision {
                    PermissionDecisionLine(decision: decision)
                }
            }
            .font(terminalFont)
            .frame(maxWidth: .infinity, alignment: .leading)
            .padding(.vertical, 5)
            .codeCard(title: item.isOpen ? "Allow this?" : "Permission")
            .conversationSheet(isPresented: $showTerminalDetails) {
                ScrollView {
                    PermissionCard(item: item, title: title, sessionId: sessionId, cwd: cwd)
                        .environment(\.terminalLook, false)
                        .padding()
                }
                .presentationDetents([.medium, .large])
            }
        } else { chatCard }
    }

    private var chatCard: some View {
        VStack(alignment: .leading, spacing: pinned ? Theme.Spacing.sm : Theme.Spacing.md) {
            HStack {
                HStack(spacing: 6) {
                    Image(systemName: "hand.raised.fill").font(.caption.weight(.medium)).foregroundStyle(Theme.attention)
                    // Floating, Code's title has no line to sit on: it is said here instead.
                    if embedded || !Theme.selected.isCode || floats {
                        Text(item.isOpen ? "Allow this?" : "Permission")
                            .font(Theme.font(.rowTitle, classic: .subheadline.weight(.semibold)))
                            .systemLabel()
                            .foregroundStyle(item.isOpen ? Theme.textPrimary : Theme.textSecondary)
                    }
                }
                Spacer()
                if item.isOpen, let expires = item.expiresAt {
                    TimelineView(.periodic(from: .now, by: 1)) { ctx in
                        if let text = ApprovalDeadline.remainingText(until: expires, now: ctx.date,
                                                                     live: Experiments.liveCountdown) {
                            Text(text)
                                .font(.caption.monospacedDigit())
                                .foregroundStyle(Theme.textSecondary)
                                .modifier(RollingCount(on: Experiments.liveCountdown, value: text))
                        } else if pinned && !item.tool.isGoalReserveApproval {
                            Text("Answer in the terminal").font(.caption2).foregroundStyle(.tertiary)
                        }
                    }
                } else if pinned && !item.tool.isGoalReserveApproval {
                    Text("or answer in the terminal").font(.caption2).foregroundStyle(.tertiary)
                }
            }

            CommandComparisonLine(item: item)
            // What it's about, compact: commands in a small monospaced well, edits as a diff.
            if let diffs = connection.existingTimeline(for: sessionId)?.diffs(for: item) {
                DiffPreview(diffs: diffs, cwd: cwd, maxLines: pinned ? 8 : 24)
            } else {
            let limit = item.tool.kind == .execute ? (pinned ? 3 : 6) : 4
            Group {
                if item.tool.kind == .execute {
                    titleText(limit: showAll ? nil : limit)
                        .padding(10)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .background(Theme.well, in: RoundedRectangle(cornerRadius: Theme.Radius.control, style: .continuous))
                } else {
                    titleText(limit: showAll ? nil : limit)
                }
            }
            .textSelection(.enabled)
            // Measured, not guessed from its length: at a large text size a short
            // command can wrap past the limit, and you must see what you approve.
            .background(alignment: .topLeading) {
                titleText(limit: nil)
                    .fixedSize(horizontal: false, vertical: true)
                    .padding(item.tool.kind == .execute ? 10 : 0)
                    .hidden()
                    .onGeometryChange(for: CGFloat.self, of: { $0.size.height }) { fullHeight = $0 }
            }
            .onGeometryChange(for: CGFloat.self, of: { $0.size.height }) { shownHeight = $0 }
            if !showAll, fullHeight > shownHeight + 1 {
                Button("Show all") { showAll = true }.font(.caption).buttonStyle(.borderless)
            }
            }
            if let reason { Text(reason).font(.footnote).foregroundStyle(.secondary) }

            if item.isOpen {
                if connection.isApproverOnlyForCurrentUser(tool: item.tool, cwd: cwd) {
                    Label("Waiting for an approver", systemImage: "lock.shield")
                        .font(.footnote.weight(.medium))
                        .foregroundStyle(Theme.textSecondary)
                        .padding(.horizontal, Theme.Spacing.md)
                        .padding(.vertical, 10)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .background(Theme.bubble, in: RoundedRectangle(cornerRadius: Theme.Radius.control, style: .continuous))
                } else {
                    if !canAnswer {
                        Text(connection.state == .connected ? "Checking whether this request is still open…" : "Reconnect to answer from this phone.")
                            .font(.footnote).foregroundStyle(.secondary)
                    }
                    #if targetEnvironment(macCatalyst)
                    let ws = connection.workspace(for: cwd)
                    let canSaveRule = !item.tool.isGoalReserveApproval && ws != nil && connection.canManageWorkspaceRules(for: cwd)
                        && item.options.contains(where: { $0.kind.isAllow })
                    let primaryOpt = item.options.first(where: { $0.kind == .allowOnce }) ?? item.options.first(where: { $0.kind.isAllow })
                    let denyOpt = item.options.first(where: { $0.kind == .rejectOnce || $0.kind == .rejectAlways })
                    let otherOpts = item.options.filter { $0.id != primaryOpt?.id && $0.id != denyOpt?.id }
                    HStack(spacing: Theme.Spacing.sm) {
                        if let denyOpt {
                            macOption(denyOpt, shortcutHint: "⌘⌫")
                        }
                        if !otherOpts.isEmpty || canSaveRule || repoRule != nil {
                            Menu {
                                ForEach(otherOpts) { opt in
                                    Button {
                                        sendOption(opt)
                                    } label: {
                                        Text(opt.label)
                                    }
                                    .disabled(sent != nil || !canAnswer)
                                }
                                if let repoRule {
                                    if !otherOpts.isEmpty { Divider() }
                                    Button {
                                        allowAlwaysHere(repoRule)
                                    } label: {
                                        Label("Always for this repo", systemImage: "checkmark.shield")
                                    }
                                    .disabled(sent != nil || !canAnswer)
                                }
                                if let ws, canSaveRule {
                                    if !otherOpts.isEmpty || repoRule != nil { Divider() }
                                    Button {
                                        showWorkspaceRule = true
                                    } label: {
                                        Label("Always allow in \(ws.name)…", systemImage: "checkmark.shield")
                                    }
                                    .disabled(sent != nil || !canAnswer)
                                }
                            } label: {
                                HStack(spacing: 4) {
                                    Text("More")
                                    Image(systemName: "chevron.down").font(.caption2.weight(.semibold))
                                }
                            }
                            .buttonStyle(StyrmanSecondaryButtonStyle())
                            .disabled(sent != nil || !canAnswer)
                        }
                        Spacer(minLength: 8)
                        if let primaryOpt {
                            macOption(primaryOpt, shortcutHint: "⌘↩")
                        }
                    }
                    #else
                    VStack(spacing: Theme.Spacing.sm) {
                        ForEach(item.options) { opt in option(opt) }
                        if let repoRule {
                            Button {
                                allowAlwaysHere(repoRule)
                            } label: {
                                Label("Always for this repo", systemImage: "checkmark.shield")
                            }
                            .buttonStyle(StyrmanSecondaryButtonStyle(fullWidth: true))
                            .disabled(sent != nil || !canAnswer)
                            .accessibilityHint(Text("Allows this, and \(repoRule.label.replacingOccurrences(of: "`", with: "")) in \(repoRule.repoName) from now on"))
                        }
                        if !item.tool.isGoalReserveApproval, let ws = connection.workspace(for: cwd),
                           connection.canManageWorkspaceRules(for: cwd),
                           item.options.contains(where: { $0.kind.isAllow }) {
                            Button {
                                showWorkspaceRule = true
                            } label: {
                                Label("Always allow in \(ws.name)…", systemImage: "checkmark.shield")
                            }
                            .buttonStyle(StyrmanSecondaryButtonStyle(fullWidth: true))
                            .disabled(sent != nil || !canAnswer)
                        }
                    }
                    #endif
                    if workspaceRuleSaved {
                        Text("Workspace rule requested · Waiting for an owner to approve")
                            .font(.caption)
                            .foregroundStyle(Theme.textSecondary)
                    }
                    if !pinned { countdown }
                }
                if let decision = item.decision {
                    PermissionDecisionLine(decision: decision)
                }
            } else if let decision = item.decision {
                PermissionDecisionLine(decision: decision, warning: item.isDenied)
            } else if let text = item.resolutionText {
                Text(text).font(.footnote).foregroundStyle(.secondary)
            }
        }
        .padding(embedded ? 0 : Theme.Spacing.md)
        .frame(maxWidth: .infinity, alignment: .leading)
        .modifier(OptionalCardChrome(enabled: !embedded, accentBar: item.isOpen ? Theme.attention : nil,
                                     filled: item.isOpen, codeTitle: item.isOpen ? "Allow this?" : "Permission",
                                     floats: floats))
        .sensoryFeedback(.success, trigger: item.isOpen) { wasOpen, isOpen in wasOpen && !isOpen && sent != nil }
        .sensoryFeedback(.impact(weight: .medium), trigger: sent) { _, new in new != nil }
        .conversationSheet(isPresented: $showWorkspaceRule) {
            if let ws = connection.workspace(for: cwd) {
                let cmd = ["command", "CommandLine", "Command"].compactMap { item.tool.input[$0]?.string }.first
                AlwaysAllowWorkspaceSheet(workspace: ws, tool: item.tool, command: cmd) { toolKind, prefix in
                    if let allow = item.options.first(where: { $0.kind == .allowOnce }) ?? item.options.first(where: { $0.kind.isAllow }) {
                        if connection.resolvePermission(session: sessionId, request: item.request, option: allow.id, failed: { sent = nil }) {
                            sent = allow.id
                            onAnswered?()
                        }
                    }
                    _ = try await connection.submitAdminRequest(.addWorkspaceRule(
                        workspace: ws.id,
                        toolKind: toolKind,
                        prefix: prefix,
                        level: .autoAllow,
                        allowShellChaining: false
                    ))
                    workspaceRuleSaved = true
                }
                .macSheet(width: 440, height: 340)
            }
        }
    }

    private func sendOption(_ opt: PermissionOption, always: Bool = false) {
        if connection.resolvePermission(session: sessionId, request: item.request, option: opt.id,
                                        alwaysPicked: always ? [] : nil,
                                        failed: { sent = nil }) {
            sent = opt.id
            onAnswered?()
            Task {
                try? await Task.sleep(for: .seconds(10))
                let open = connection.timeline(for: sessionId).openPermissions.contains { $0.request == item.request }
                if open, sent == opt.id { sent = nil }
            }
        }
    }

    #if targetEnvironment(macCatalyst)
    @ViewBuilder
    private func macOption(_ opt: PermissionOption, shortcutHint: String) -> some View {
        let (head, _) = OptionLabel.split(opt.label)
        let deny = opt.kind == .rejectOnce || opt.kind == .rejectAlways
        let primary = opt.kind == .allowOnce
        let label = HStack(spacing: 6) {
            if sent == opt.id {
                ProgressView().controlSize(.mini)
            } else {
                Image(systemName: deny ? "xmark" : "checkmark")
                    .font(.caption.weight(.semibold))
            }
            Text(approvalTitle(head, kind: opt.kind)).lineLimit(1)
            Text(shortcutHint)
                .font(.caption2.weight(.medium))
                .opacity(0.65)
        }
        if deny {
            Button { sendOption(opt) } label: { label }
                .buttonStyle(StyrmanDestructiveButtonStyle())
                .disabled(sent != nil || !canAnswer)
        } else if primary {
            Button { sendOption(opt) } label: { label }
                .buttonStyle(StyrmanPrimaryButtonStyle())
                .disabled(sent != nil || !canAnswer)
        } else {
            Button { sendOption(opt) } label: { label }
                .buttonStyle(StyrmanSecondaryButtonStyle())
                .disabled(sent != nil || !canAnswer)
        }
    }
    #endif

    /// Pinned over the message box in a look with glass: the card floats.
    private var floats: Bool { pinned && !embedded && item.isOpen && Theme.tokens?.glass == true }

    private struct OptionalCardChrome: ViewModifier {
        let enabled: Bool
        let accentBar: Color?
        let filled: Bool
        let codeTitle: String
        var floats = false

        @ViewBuilder func body(content: Content) -> some View {
            if enabled, floats {
                content.floatingSurface(.regularMaterial,
                                        in: RoundedRectangle(cornerRadius: Theme.Radius.composer, style: .continuous),
                                        tint: accentBar)
            } else if enabled {
                content.styrmanCard(accentBar: accentBar, filled: filled, codeTitle: codeTitle)
            } else {
                content
            }
        }
    }

    private func approvalTitle(_ title: String, kind: OptionKind) -> String {
        switch kind {
        case .allowOnce: Theme.selected.approvalLabel(title, allow: true)
        case .rejectOnce: Theme.selected.approvalLabel(title, allow: false)
        default: title
        }
    }

    /// One option as a full-width row of the same shape as the others.
    private func option(_ opt: PermissionOption) -> some View {
        let (head, code) = OptionLabel.split(opt.label)
        let deny = opt.kind == .rejectOnce || opt.kind == .rejectAlways
        let primary = opt.kind == .allowOnce
        // Allow once is the answer most of the time: a solid button. Always-allow is quieter,
        // and Deny is red but outlined so it doesn't compete.
        return Button {
            if connection.resolvePermission(session: sessionId, request: item.request, option: opt.id,
                                            failed: { sent = nil }) {
                sent = opt.id
                onAnswered?()
                // The card closes when the Mac reports the answer. If it hasn't after
                // 10 s, unlock the buttons so you can try again.
                Task {
                    try? await Task.sleep(for: .seconds(10))
                    // `item` is a copy from when the card was drawn: ask the timeline.
                    let open = connection.timeline(for: sessionId).openPermissions.contains { $0.request == item.request }
                    if open, sent == opt.id { sent = nil }
                }
            }
        } label: {
            HStack(alignment: .center, spacing: 10) {
                Group {
                    if sent == opt.id {
                        ProgressView().controlSize(.small)
                    } else {
                        Image(systemName: deny ? "xmark" : opt.kind == .allowAlways ? "checkmark.seal" : opt.kind == .other ? "circle" : "checkmark")
                            .font(.callout.weight(.medium))
                    }
                }
                .frame(width: 20)
                VStack(alignment: .leading, spacing: 2) {
                    Text(approvalTitle(head, kind: opt.kind)).font(.subheadline.weight(.semibold)).lineLimit(2)
                    if let code {
                        Text(code)
                            .font(.system(.caption, design: .monospaced))
                            .lineLimit(1)
                            .truncationMode(.middle)
                            .opacity(0.8)
                    }
                }
                Spacer(minLength: 0)
            }
            .multilineTextAlignment(.leading)
            .padding(.horizontal, Theme.Spacing.md).padding(.vertical, 10)
            .frame(maxWidth: .infinity, minHeight: Theme.tokens?.buttonMinHeight ?? 44, alignment: .leading)
            .foregroundStyle(primary ? Theme.onSolid : deny ? Theme.error : Theme.textPrimary)
            .background(primary ? AnyShapeStyle(Theme.solid) : AnyShapeStyle(deny ? Theme.denyWash : Theme.bubble),
                        in: RoundedRectangle(cornerRadius: Theme.Radius.control, style: .continuous))
            .overlay(RoundedRectangle(cornerRadius: Theme.Radius.control, style: .continuous)
                .strokeBorder(deny ? Theme.denyStroke : .clear, lineWidth: 1))
            .contentShape(RoundedRectangle(cornerRadius: Theme.Radius.control, style: .continuous))
        }
        .buttonStyle(.plain)
        .disabled(sent != nil || !canAnswer)
        .opacity(sent != nil && sent != opt.id ? 0.5 : 1)
    }

    @ViewBuilder private var countdown: some View {
        if let expires = item.expiresAt {
            TimelineView(.periodic(from: .now, by: 1)) { ctx in
                let left = Int(expires.timeIntervalSince(ctx.date).rounded(.up))
                Text(left > 0 ? "Answer here or in the terminal" : "Answer in the terminal")
                    .font(.caption).foregroundStyle(.secondary).monospacedDigit()
            }
        } else {
            Text("Answer here or in the terminal").font(.caption).foregroundStyle(.secondary)
        }
    }
}

struct PermissionDecisionLine: View {
    @Environment(\.restoreConversationFocus) private var restoreFocus
    @State private var presentedSettings: PermissionRulesDestination?
    private let text: String
    private let warning: Bool
    private let settings: PermissionRulesDestination?

    init(decision: PermissionDecision, warning: Bool = false) {
        text = decision.displayText
        self.warning = warning
        settings = switch decision.destination {
        case .alwaysAllow: .alwaysAllow
        case .workspaceRules: .workspaceRules(decision.workspaceID)
        case .savedAnswers: .savedAnswers
        case nil: nil
        }
    }

    var body: some View {
        Group {
            if let settings {
                Button { presentedSettings = settings } label: {
                    HStack(alignment: .firstTextBaseline, spacing: 4) {
                        Text(text)
                        Image(systemName: "chevron.right").font(.caption2.weight(.semibold))
                    }
                }
                .buttonStyle(.plain)
                .accessibilityHint("Opens approval rule settings")
                .waitingSheet(item: $presentedSettings, onDismiss: { restoreFocus() }) { settings in
                    PermissionRuleSettingsSheet(destination: settings)
                }
            } else {
                Text(text)
            }
        }
        .font(.caption)
        .foregroundStyle(warning ? Theme.warning : Theme.textSecondary)
    }
}

private enum PermissionRulesDestination: Hashable, Identifiable {
    case alwaysAllow
    case savedAnswers
    case workspaceRules(String?)

    var id: Self { self }
}

private struct PermissionRuleSettingsSheet: View {
    @Environment(DaemonConnection.self) private var connection
    @Environment(\.dismiss) private var dismiss
    @State private var requestedWorkspaceRules = false
    let destination: PermissionRulesDestination

    var body: some View {
        NavigationStack {
            Group {
                switch destination {
                case .alwaysAllow:
                    Form { AllowRulesSection(connection: connection) }
                        .navigationTitle("Always allow")
                case .savedAnswers:
                    Form { SavedAnswersSection(connection: connection) }
                        .navigationTitle("Saved answers")
                case .workspaceRules(let workspaceID):
                    WorkspaceRulesView(connection: connection, workspaceID: workspaceID)
                }
            }
            .toolbar {
                ToolbarItem(placement: .confirmationAction) {
                    Button("Done") { dismiss() }
                }
            }
        }
        .macSheet(width: 560, height: 560)
        .task {
            guard case .workspaceRules = destination, !requestedWorkspaceRules else { return }
            requestedWorkspaceRules = true
            await connection.refreshTeamState()
        }
    }
}

/// Quiet countdown copy for an approval card with a daemon-supplied deadline.
/// The digits of a count roll as it changes (the live countdown). Off: nothing is added.
private struct RollingCount: ViewModifier {
    let on: Bool
    let value: String

    @ViewBuilder
    func body(content: Content) -> some View {
        if on {
            content.contentTransition(.numericText(countsDown: true)).animation(Theme.Motion.snappy, value: value)
        } else {
            content
        }
    }
}

enum ApprovalDeadline {
    /// Returns `"2 min left"` or `"45s left"` while time remains, or `nil` once expired.
    /// `live`: the time left as `"4:32"`, to count down by the second.
    static func remainingText(until expires: Date, now: Date, live: Bool = false) -> String? {
        let left = Int(expires.timeIntervalSince(now).rounded(.up))
        guard left > 0 else { return nil }
        if live { return "\(left / 60):" + String(format: "%02d", left % 60) }
        if left >= 60 {
            let mins = (left + 59) / 60
            return "\(mins) min left"
        }
        return "\(left)s left"
    }
}

/// Option labels for the phone: the agent's long wording, made short.
enum OptionLabel {
    /// "Yes, and don't ask again for commands that start with `xcodebuild …`"
    /// → ("Always allow commands starting with", "xcodebuild …").
    static func split(_ label: String) -> (String, String?) {
        var head = label
        var code: String?
        if let open = label.firstIndex(of: "`"),
           let close = label[label.index(after: open)...].firstIndex(of: "`") {
            code = String(label[label.index(after: open)..<close])
            head = String(label[..<open]).trimmingCharacters(in: .whitespaces)
        }
        let rewrites: [(String, String)] = [
            ("Yes, and don't ask again for commands that start with", "Always allow commands starting with"),
            ("Yes, and don't ask again for these files", "Always allow edits to these files"),
            ("Yes, and don't ask again", "Always allow"),
            ("Yes, proceed", "Allow once"),
            ("No, and tell Codex what to do differently", "Deny and tell Codex what to do"),
        ]
        for (from, to) in rewrites where head.hasPrefix(from) {
            head = to + head.dropFirst(from.count)
            break
        }
        return (head.isEmpty ? label : head, code)
    }
}

struct PlanCard: View {
    let entries: [PlanEntry]

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            if !Theme.selected.isCode {
                Label("Plan", systemImage: "list.bullet").font(.subheadline.weight(.semibold))
            }
            ForEach(Array(entries.enumerated()), id: \.offset) { _, e in
                HStack(alignment: .firstTextBaseline, spacing: 8) {
                    Image(systemName: e.status == "completed" ? "checkmark.circle.fill" : e.status == "in_progress" ? "circle.dotted" : "circle")
                        .foregroundStyle(e.status == "completed" ? AnyShapeStyle(.green) : AnyShapeStyle(.secondary))
                    Text(e.content).strikethrough(e.status == "completed").foregroundStyle(e.status == "completed" ? .secondary : .primary)
                }
                .font(.callout)
            }
        }
        .padding(12)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(.background.secondary, in: RoundedRectangle(cornerRadius: Theme.selected.radius(12)))
        .codeOutline(title: "Plan")
    }
}

/// One step, as the Claude app shows it when you tap it: the tool's name on top,
/// what the step was for, then its command and its output, each with a copy button.
struct ToolDetailView: View {
    let item: ToolItem
    let title: String
    @Environment(\.dismiss) private var dismiss

    var body: some View {
        NavigationStack {
            ScrollView {
                StepDetail(item: item, title: title).padding(16)
            }
            .navigationTitle(item.tool.name)
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .topBarLeading) {
                    Button { dismiss() } label: { Image(systemName: "xmark") }.accessibilityLabel("Close")
                }
            }
        }
        .presentationDetents([.medium, .large])
        .presentationDragIndicator(.visible)
    }
}

/// A step's details: what it was for (unless `heading` is off), its command or
/// input, an edit's changes, and its output.
struct StepDetail: View {
    let item: ToolItem
    let title: String
    var heading = true

    /// Long output shows its first part (a whole log would make scrolling crawl).
    static let maxOutput = 20_000

    private var outputText: String {
        guard let output = item.output else {
            return item.status == .completed || item.status == .failed ? "(no output)" : "Still running…"
        }
        let text = output.displayText
        if text.isEmpty { return "(no output)" }
        return text.count > Self.maxOutput ? String(text.prefix(Self.maxOutput)) + "\n…" : text
    }

    var body: some View {
        let shell = item.tool.kind == .execute
        VStack(alignment: .leading, spacing: 18) {
            if heading, shell, let d = item.tool.input["description"]?.string {
                Text(d).font(.title3)
            }
            DetailCard(label: shell ? "Command" : "Input", copy: title) {
                Text(shell ? ShellHighlight.attributed(title) : AttributedString(title))
            }
            if item.tool.kind == .edit, let diffs = FileDiff.from(item.tool) {
                VStack(alignment: .leading, spacing: 8) {
                    Text("Changes").font(.subheadline).foregroundStyle(.secondary)
                    DiffPreview(diffs: diffs)
                }
            }
            DetailCard(label: "Output", copy: outputText) {
                Text(outputText)
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }
}

/// "Command" / "Output": a label with a copy button, the text in a rounded card.
struct DetailCard<Content: View>: View {
    let label: String
    let copy: String
    @ViewBuilder let content: Content
    @State private var copied = false

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack {
                Text(label).font(.subheadline).foregroundStyle(.secondary)
                Spacer()
                Button {
                    UIPasteboard.general.string = copy
                    copied = true
                    Task { try? await Task.sleep(for: .seconds(1.5)); copied = false }
                } label: {
                    Image(systemName: copied ? "checkmark" : "doc.on.doc").font(.footnote)
                }
                .foregroundStyle(.secondary)
                .accessibilityLabel("Copy \(label.lowercased())")
            }
            content
                .font(.system(.footnote, design: .monospaced))
                .textSelection(.enabled)
                .frame(maxWidth: .infinity, alignment: .leading)
                .padding(14)
                .background(Color(.secondarySystemBackground), in: RoundedRectangle(cornerRadius: 16, style: .continuous))
        }
    }
}

/// A shell command coloured the way the Claude app does: commands in orange,
/// quoted strings in green, the rest plain.
enum ShellHighlight {
    static let command = Color(red: 0.95, green: 0.55, blue: 0.35)
    static let string = Color(red: 0.55, green: 0.78, blue: 0.45)

    static func attributed(_ cmd: String) -> AttributedString {
        var out = AttributedString()
        var word = ""
        var atStart = true   // the next word is a command
        var quote: Character? = nil
        var str = ""
        func flushWord() {
            guard !word.isEmpty else { return }
            var a = AttributedString(word)
            // `VAR=value` before a command isn't the command.
            if atStart, !word.contains("=") { a.foregroundColor = command; atStart = false }
            else if atStart, word.contains("=") { /* still waiting for the command */ }
            out += a
            word = ""
        }
        var chars = Array(cmd)[...]
        while let c = chars.first {
            chars = chars.dropFirst()
            if let q = quote {
                str.append(c)
                if c == q { var a = AttributedString(str); a.foregroundColor = string; out += a; str = ""; quote = nil }
                continue
            }
            switch c {
            case "'", "\"":
                flushWord(); atStart = false; quote = c; str = String(c)
            case " ", "\t":
                flushWord(); out += AttributedString(String(c))
            case "\n", ";", "|", "&", "(":
                flushWord(); out += AttributedString(String(c)); atStart = true
            default:
                word.append(c)
            }
        }
        flushWord()
        if !str.isEmpty { var a = AttributedString(str); a.foregroundColor = string; out += a }
        return out
    }
}


/// Pure timing rule for switching the empty Composer's disabled Send button into Stop.
enum ComposerStop {
    static let delay: TimeInterval = 1.5

    static func shouldShow(
        canStop: Bool,
        status: SessionStatus,
        sending: Bool,
        isEmpty: Bool,
        armedAt: Date?,
        now: Date
    ) -> Bool {
        guard canStop,
              status == .working || status == .needsApproval,
              !sending,
              isEmpty,
              let armedAt else {
            return false
        }
        return now.timeIntervalSince(armedAt) >= delay
    }
}

/// Message box at the bottom of a session.
struct Composer: View, Equatable {
    @Environment(\.terminalLook) private var terminal
    @Environment(\.terminalFont) private var terminalFont
    @Environment(\.terminalAccent) private var terminalAccent
    @Environment(DaemonConnection.self) private var connection
    let sessionId: String
    let status: SessionStatus
    let agent: String
    /// Its agent, for Code's tint on the box (Claude orange, Codex green, agy blue).
    var agentKind: AgentKind? = nil
    /// The session's folder (for ideas kept for it). Passed in: reading the session
    /// list here redrew the box whenever any session changed.
    var folder: String? = nil
    var checkoutActivity: CheckoutActivity? = nil
    /// Walk mode: it starts dictation here, and has the box send or drop it.
    let walk: WalkMode?
    let voiceControls: () -> WalkMode
    /// Runs in `styr`: its turn can be stopped from here.
    var canStop = false
    /// The agent's usage limits, shown quietly in the box's bottom row.
    var usage: UsageProvider? = nil
    /// The session's model ("Opus 5.5 · high"), shown by the message box and tapped
    /// to switch; nil when it can't be switched from here.
    var model: String? = nil
    var chooseModel: () -> Void = {}
    /// One-shot text to place in the composer and focus (e.g. "Ask…" from the session menu).
    @Binding var prefill: String?
    var drafts: ComposerDrafts = .standard
    var recallEditorID: UUID? = nil
    var followUp: FollowUpDraft? = nil
    var followUpTimeline: SessionTimeline? = nil
    var focusBlocked = false
    var focusGeneration = 0
    @Environment(\.conversationFocusGeneration) private var outerFocusGeneration
    var previousAgent: (() -> Void)? = nil
    var nextAgent: (() -> Void)? = nil
    /// Where `previousAgent` and `nextAgent` go (empty for none): when these
    /// change, the keyboard commands are replaced.
    var agentTargets: [String] = []
    @Environment(\.scenePhase) private var scenePhase
    @State private var focusRequest = 0
    @State private var inputFocused = false
    @State private var input = ComposerInput()
    private var text: String {
        get { input.text }
        nonmutating set { input.text = newValue }
    }
    private func registerRecallEditor() {
        guard let recallEditorID else { return }
        let input = input
        let transcript = $takesTranscript
        let dictation = dictation
        drafts.registerEditor(recallEditorID, for: sessionId, text: { input.text }, clear: { input.text = "" }) { prompt in
            if transcript.wrappedValue {
                transcript.wrappedValue = false
                dictation?.stop()
            }
            input.text = ComposerDrafts.appending(prompt, to: input.text)
            return input.text
        }
    }
    @FocusState private var focused: Bool
    private func requestKeyboardFocus() async {
        do { try await Task.sleep(for: .milliseconds(100)) } catch { return }
        guard !focusBlocked, !pickingPhotos, !pickingFiles, scenePhase == .active, status != .done else { return }
        #if !targetEnvironment(macCatalyst)
        guard GCKeyboard.coalesced != nil else { return }
        #endif
        focusRequest += 1
    }

    /// Shared with walk mode, so the words it listens for land in this box.
    private var dictation: Dictation? { walk?.dictation }
    private var isDictating: Bool { dictation?.isListening == true }
    /// What was in the box when dictation started; the transcript is added to it.
    @State private var beforeDictation = ""
    /// Dictation's words go into the box: from starting it until the message is
    /// sent. Recognition hands over its final words a moment after it stops; once
    /// sent, they'd put the message back in the box.
    @State private var takesTranscript = false
    private var attachments: [Attachment] {
        get { drafts.localAttachments(for: sessionId) }
        nonmutating set { drafts.saveLocalAttachments(newValue, for: sessionId) }
    }
    private var attachmentPaths: [String] { drafts.attachmentPaths(for: sessionId) }
    @State private var photoItems: [PhotosPickerItem] = []
    @State private var pickingFiles = false
    @State private var pickingPhotos = false
    private var sending: Bool { drafts.isUploading(for: sessionId) }
    private var preparingAttachments: Bool { drafts.isPreparingAttachments(for: sessionId) }
    /// The session an attachment send is for (nil once you switch away).
    @State private var sendingFor: String?
    /// When the composer became eligible to flip from Send to Stop (delayed by 1.5 s
    /// after sending or after the agent starts working so a quick double-tap can't stop it).
    @State private var stopArmedAt: Date?
    @State private var stopReady = false
    @State private var stopTimer: Task<Void, Never>?
    #if targetEnvironment(macCatalyst)
    /// Registration token for ⌘V image paste while this box is active.
    @State private var pasteToken = UUID()
    #endif

    /// What the session view hands in, compared so its redraws (every event of a
    /// working agent) don't redraw the box under your typing. The actions are left
    /// out: they change with `agentTargets`, `walk` and `sessionId`, which are compared.
    nonisolated static func == (a: Self, b: Self) -> Bool {
        a.sessionId == b.sessionId && a.status == b.status && a.agent == b.agent && a.folder == b.folder
            && a.checkoutActivity == b.checkoutActivity
            && a.walk === b.walk && a.canStop == b.canStop
            && a.usage?.id == b.usage?.id && a.usage?.observedAtMs == b.usage?.observedAtMs
            && a.usage?.windows.count == b.usage?.windows.count
            && a.model == b.model && a._prefill.wrappedValue == b._prefill.wrappedValue
            && a.focusBlocked == b.focusBlocked && a.focusGeneration == b.focusGeneration
            && a.agentTargets == b.agentTargets && a.drafts === b.drafts && a.recallEditorID == b.recallEditorID
            && a.followUp == b.followUp && a.followUpTimeline === b.followUpTimeline
    }

    /// Text goes even while the Mac isn't connected (it waits on the phone);
    /// attachments must be uploaded first.
    private var canSend: Bool {
        status != .done && !sending && !preparingAttachments
            && (attachments.isEmpty ? !isEmpty : connection.state == .connected)
    }

    private var quote: String? { drafts.quote(for: sessionId) }

    /// The open single-question card in this conversation, which a typed message
    /// answers (attachments still send as a message).
    private var answerCard: PermissionItem? {
        guard attachments.isEmpty, connection.state == .connected,
              let timeline = connection.existingTimeline(for: sessionId) else { return nil }
        return AgentQuestion.freeTextTarget(in: timeline.openPermissions)
    }

    private var canPrepareFollowUp: Bool {
        followUp == nil && (status == .working || status == .needsApproval)
            && !sending && !preparingAttachments
            && (input.content == .text || !attachmentPaths.isEmpty || !attachments.isEmpty)
            && (attachments.isEmpty || connection.state == .connected)
            && followUpTimeline?.activeFollowUpTurn != nil
    }

    private func prepareFollowUp() {
        guard canPrepareFollowUp, let turnStart = followUpTimeline?.activeFollowUpTurn,
              let summary = connection.session(sessionId), summary.acceptsPrompts,
              summary.status == .working || summary.status == .needsApproval,
              drafts.followUp(for: sessionId) == nil else { return }
        takesTranscript = false
        dictation?.stop()
        walk?.boxSent()
        let draftText = text
        withUploadedAttachments { paths in
            guard drafts.followUp(for: sessionId) == nil else { return false }
            drafts.saveFollowUp(FollowUpDraft(text: draftText, turnStart: turnStart, attachmentPaths: paths), for: sessionId)
            drafts.clearText(ifUnchanged: draftText, for: sessionId)
            return true
        }
    }

    private func sendFollowUp(_ draft: FollowUpDraft) {
        guard !sending, let summary = connection.session(sessionId),
              summary.acceptsPrompts, summary.status != .done,
              drafts.followUp(for: sessionId)?.turnStart == draft.turnStart else { return }
        let sentQuote = quote
        if connection.sendPrompt(session: sessionId, text: draft.message(quote: sentQuote)) {
            drafts.clearSentQuote(sentQuote, for: sessionId)
            drafts.saveFollowUp(nil, for: sessionId)
            armStopDelay()
        }
    }

    private func editFollowUp(_ draft: FollowUpDraft) {
        guard drafts.followUp(for: sessionId)?.turnStart == draft.turnStart else { return }
        takesTranscript = false
        dictation?.stop()
        text = draft.editing(existingText: text)
        drafts.saveText(text, for: sessionId)
        drafts.addAttachmentPaths(draft.attachmentPaths, for: sessionId)
        drafts.saveFollowUp(nil, for: sessionId)
        focused = true
    }

    private var isEmpty: Bool {
        input.content != .text && attachments.isEmpty && attachmentPaths.isEmpty && quote == nil
    }

    private var showsStop: Bool {
        stopReady && ComposerStop.shouldShow(
            canStop: canStop,
            status: status,
            sending: sending,
            isEmpty: isEmpty,
            armedAt: stopArmedAt,
            now: Date()
        )
    }

    private func armStopDelay(from date: Date = Date()) {
        stopTimer?.cancel()
        stopArmedAt = date
        stopReady = false
        stopTimer = Task {
            try? await Task.sleep(for: .seconds(ComposerStop.delay))
            guard !Task.isCancelled else { return }
            stopReady = true
        }
    }

    private func disarmStop() {
        stopTimer?.cancel()
        stopTimer = nil
        stopArmedAt = nil
        stopReady = false
    }

    private func send() {
        guard canSend else { return }
        takesTranscript = false
        dictation?.stop()
        walk?.boxSent()
        let draftText = text
        let sentQuote = quote
        let message = QuoteReply.compose(excerpt: sentQuote, text: draftText)
        // An open question takes the message as its free-text answer, through the
        // card's own answer path (with its request id).
        if let card = answerCard, let option = AgentQuestion.freeTextOption(card, text: message) {
            if connection.resolvePermission(session: sessionId, request: card.request, option: option,
                                            failed: { connection.lastError = "Your answer wasn't accepted. Try again, or answer in the terminal." }) {
                drafts.clearSentQuote(sentQuote, for: sessionId)
                drafts.clearText(ifUnchanged: draftText, for: sessionId)
            }
            return
        }
        withUploadedAttachments { paths in
            guard connection.sendPrompt(session: sessionId, text: AttachedFiles.compose(message, paths: paths)) else { return false }
            drafts.clearSentQuote(sentQuote, for: sessionId)
            drafts.clearText(ifUnchanged: draftText, for: sessionId)
            if !sending || sendingFor == sessionId { armStopDelay() }
            return true
        }
    }

    /// Keep the composer intact until every upload and the requested action succeed.
    private func withUploadedAttachments(_ finish: @escaping ([String]) -> Bool) {
        let savedPaths = attachmentPaths
        let files = attachments
        if files.isEmpty {
            if finish(savedPaths) { drafts.removeAttachmentPaths(savedPaths, for: sessionId) }
            return
        }
        let target = sessionId
        drafts.setUploading(true, for: target)
        sendingFor = target
        Task {
            defer { drafts.setUploading(false, for: target) }
            var paths = savedPaths
            for f in files {
                do {
                    switch f.content {
                    case .data(let data):
                        paths.append(try await connection.upload(session: target, name: f.name, data: data))
                    case .movie(let file):
                        paths.append(try await connection.upload(session: target, name: f.name, file: file.url))
                    }
                } catch {
                    connection.lastError = "Couldn't upload \(f.name): \(error.localizedDescription)"
                    return
                }
            }
            guard finish(paths) else { return }
            let uploadedIDs = Set(files.map(\.id))
            attachments.removeAll { uploadedIDs.contains($0.id) }
            drafts.removeAttachmentPaths(savedPaths, for: target)
        }
    }

    @ViewBuilder private var composerLeading: some View {
            Menu {
                // A PhotosPicker inside a Menu often never opens (the menu closes
                // first): open it from outside instead.
                Button { pickingPhotos = true } label: { Label("Photos and Videos", systemImage: "photo.on.rectangle") }
                Button { pickingFiles = true } label: { Label("Files", systemImage: "folder") }
            } label: {
                Image(systemName: "plus")
                    .font(.body.weight(.medium))
                    .frame(width: Theme.tokens?.composerTarget ?? 34, height: Theme.tokens?.composerTarget ?? 34)
                    .contentShape(Rectangle())
            }
            // No button bezel (the Mac draws one around a menu by default).
            .menuStyle(.button)
            .buttonStyle(.plain)
            .menuIndicator(.hidden)
            .foregroundStyle(Theme.textSecondary)
            .disabled(connection.isDemo || status == .done || sending || preparingAttachments)
            .accessibilityLabel("Attach images, videos or files")

            // Ideas kept for later: one goes into this box.
            if !connection.isDemo {
                IdeasButton(folder: folder,
                            machine: connection.credentials?.deviceId) { idea in
                    text = text.isEmpty ? idea : text + "\n" + idea
                    focused = true
                }
            }

            // The model, where you write (as the Claude app has it), not in the ⋯ menu.
            if let model {
                Button(action: chooseModel) {
                    HStack(spacing: 3) {
                        Text(model).lineLimit(1)
                        Image(systemName: "chevron.up.chevron.down").font(.caption2)
                    }
                    .font(.callout.weight(.medium))
                    .padding(.horizontal, 6)
                    .frame(minHeight: 34)
                    .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .foregroundStyle(Theme.textSecondary)
                .help("Model")
                .accessibilityLabel("Model: \(model)")
            }
    }

    @ViewBuilder private var composerTrailing: some View {
            Button {
                // Walk mode listening: stop it here and finish the message by hand.
                let walk = voiceControls()
                let dictation = walk.dictation
                if walk.phase == .listening { return walk.takeOver() }
                walk.takeOver()
                if !dictation.isListening {
                    beforeDictation = text.isEmpty || text.hasSuffix(" ") ? text : text + " "
                    takesTranscript = true
                    focused = false
                }
                Task { await dictation.toggle() }
            } label: {
                Image(systemName: isDictating ? "stop.circle.fill" : "mic")
                    .font(.body.weight(.medium))
                    .symbolEffect(.pulse, isActive: isDictating)
                    .frame(width: Theme.tokens?.composerTarget ?? 34, height: Theme.tokens?.composerTarget ?? 34)
                    .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .foregroundStyle(isDictating ? Theme.error : Theme.textSecondary)
            .disabled(connection.isDemo || status == .done)
            .accessibilityLabel(isDictating ? "Stop dictation" : "Dictate")

            if showsStop {
                // Nothing typed while it works: stop its turn instead (Esc on the Mac).
                Button { connection.interrupt(sessionId) } label: {
                    Image(systemName: "stop.fill")
                        .font(.caption.weight(.bold))
                        .foregroundStyle(Theme.onSolid)
                        .frame(width: Theme.tokens?.sendDisc ?? 32, height: Theme.tokens?.sendDisc ?? 32)
                        .background(codeTint ?? Theme.solid, in: Circle())
                        // The target, larger than the disc (nil in Classic: no frame).
                        .frame(width: Theme.tokens?.composerTarget, height: Theme.tokens?.composerTarget)
                        .contentShape(Theme.tokens == nil ? AnyShape(Circle()) : AnyShape(Rectangle()))
                }
                .buttonStyle(.plain)
                .accessibilityLabel("Stop \(agent)")
                .sensoryFeedback(.impact(weight: .medium), trigger: status)
            } else {
                Button(action: send) {
                    Group {
                        if sending {
                            ProgressView().tint(Theme.onSolid)
                        } else {
                            Image(systemName: "arrow.up").font(.subheadline.weight(.semibold))
                        }
                    }
                    .foregroundStyle(canSend || sending ? Theme.onSolid : Theme.textSecondary)
                    .frame(width: Theme.tokens?.sendDisc ?? 32, height: Theme.tokens?.sendDisc ?? 32)
                    .background(canSend || sending ? (codeTint ?? Theme.solid) : Theme.bubble, in: Circle())
                    .frame(width: Theme.tokens?.composerTarget, height: Theme.tokens?.composerTarget)
                    .contentShape(Theme.tokens == nil ? AnyShape(Circle()) : AnyShape(Rectangle()))
                }
                .buttonStyle(.plain)
                .disabled(!canSend)
                .accessibilityLabel("Send")
            }
    }

    /// In Code the box takes its agent's colour; Standard keeps its own.
    private var codeTint: Color? {
        guard Theme.selected.isCode, let agentKind else { return nil }
        return Theme.color(for: agentKind)
    }

    var body: some View { keyboardBehavior(composerContent) }

    private func keyboardBehavior<Content: View>(_ content: Content) -> some View {
        content
            .task(id: sessionId) { await requestKeyboardFocus() }
            .onChange(of: focusGeneration) { _, _ in Task { await requestKeyboardFocus() } }
            .onChange(of: outerFocusGeneration) { _, _ in Task { await requestKeyboardFocus() } }
            .onChange(of: focusBlocked) { _, blocked in
                if !blocked { Task { await requestKeyboardFocus() } }
            }
            .onChange(of: pickingPhotos) { _, open in
                if !open { Task { await requestKeyboardFocus() } }
            }
            .onChange(of: pickingFiles) { _, open in
                if !open { Task { await requestKeyboardFocus() } }
            }
            .onChange(of: scenePhase) { _, phase in
                if phase == .active { Task { await requestKeyboardFocus() } }
            }
            .onReceive(NotificationCenter.default.publisher(for: .GCKeyboardDidConnect)) { _ in
                Task { await requestKeyboardFocus() }
            }
            .onReceive(NotificationCenter.default.publisher(for: UIWindow.didBecomeKeyNotification)) { _ in
                Task { await requestKeyboardFocus() }
            }
            .agentKeyboardCommands(key: [sessionId, focusBlocked ? "blocked" : "", plainAgentKeys ? "plain" : ""] + agentTargets) {
                AgentKeyboardCommands(plain: plainAgentKeys,
                                      previous: focusBlocked ? nil : previousAgent, next: focusBlocked ? nil : nextAgent)
            }
    }

    private var plainAgentKeys: Bool {
        !focusBlocked && (focused || inputFocused) && input.content == .empty
    }

    /// One tap sends the saved quick prompt; the text in the box is left alone.
    private var quickPromptButton: some View {
        QuickPromptButton(disabled: status == .done || sending) { prompt in
            if connection.sendPrompt(session: sessionId, text: prompt) { armStopDelay() }
        }
    }

    private var composerContent: some View {
        VStack(alignment: .leading, spacing: 6) {
            if status == .done {
                Text("This session has ended.").font(.caption).foregroundStyle(.secondary)
            }
            if status == .waiting, connection.state == .connected, connection.sessionsLoaded,
               let activity = checkoutActivity {
                CheckoutWarning(peers: activity.peers, startInOwnBranch: connection.sessionBranchesSupported ? {
                    if let agent = connection.session(sessionId)?.agent {
                        let prompt = QuoteReply.compose(excerpt: quote, text: text)
                            .trimmingCharacters(in: .whitespacesAndNewlines)
                        if connection.startSession(agent: agent, cwd: activity.cwd,
                                                   prompt: prompt.isEmpty ? nil : prompt, worktree: true) {
                            // The text (and quote) went to the new session: don't leave them here too.
                            text = ""
                            drafts.removeQuote(for: sessionId)
                        }
                    }
                } : nil)
                .frame(maxWidth: terminal ? .infinity : Theme.readingWidth, alignment: .leading)
                .frame(maxWidth: .infinity)
            }
            if let quote {
                QuotePreview(excerpt: quote) { drafts.removeQuote(for: sessionId) }
                    .frame(maxWidth: terminal ? .infinity : Theme.readingWidth)
                    .frame(maxWidth: .infinity)
            }
            if let followUp {
                FollowUpPreview(draft: followUp,
                                send: status != .done && !sending ? { sendFollowUp(followUp) } : nil,
                                edit: status != .done && !sending ? { editFollowUp(followUp) } : nil,
                                discard: { drafts.saveFollowUp(nil, for: sessionId) })
                    .frame(maxWidth: terminal ? .infinity : Theme.readingWidth)
                    .frame(maxWidth: .infinity)
            } else if canPrepareFollowUp {
                Button("Prepare follow-up", action: prepareFollowUp)
                    .buttonStyle(.borderless)
                    .font(.footnote.weight(.medium))
                    .frame(maxWidth: terminal ? .infinity : Theme.readingWidth, alignment: .leading)
                    .frame(maxWidth: .infinity)
            }
            // Single rounded pill: one line when empty, growing upward as you type.
            VStack(alignment: .leading, spacing: 4) {
                // Always there (with or without usage), so the box keeps its height.
                HStack(spacing: 8) {
                    if let usage, !usage.windows.isEmpty {
                        UsageLine(provider: usage)
                    }
                    Spacer(minLength: 8)
                    quickPromptButton
                }
                .padding(.horizontal, 12).padding(.top, 6)
                if preparingAttachments {
                    HStack(spacing: 6) {
                        ProgressView().controlSize(.small)
                        Text("Preparing attachments…").font(.caption).foregroundStyle(.secondary)
                    }
                    .padding(.horizontal, 10)
                }
                // Pasted and attached files inside the box, above your text (outside it
                // they floated over the conversation, off to the left).
                if !attachments.isEmpty || !attachmentPaths.isEmpty {
                    ScrollView(.horizontal, showsIndicators: false) {
                        HStack(spacing: 8) {
                            ForEach(attachments) { a in
                                AttachmentChip(attachment: a) { attachments.removeAll { $0.id == a.id } }
                            }
                            ForEach(attachmentPaths, id: \.self) { path in
                                let name = AttachedFiles.displayName(path)
                                HStack(spacing: 6) {
                                    AttachedFileChip(name: name)
                                    Button {
                                        drafts.removeAttachmentPaths([path], for: sessionId)
                                    } label: {
                                        Image(systemName: "xmark.circle.fill").foregroundStyle(.secondary)
                                    }
                                    .buttonStyle(.plain)
                                    .accessibilityLabel("Remove \(name)")
                                }
                            }
                        }
                        .disabled(sending)
                        .padding(.vertical, 2)
                    }
                    .padding(.horizontal, 10).padding(.top, 6)
                }
                // The text on top, full width, and the buttons in a row under it,
                // always: switching layouts as you started typing made the box jump
                // (and side by side the buttons squeezed the text into a column).
                if answerCard != nil {
                    Text("Your message answers the question")
                        .font(.caption).foregroundStyle(.secondary)
                        .padding(.horizontal, 12).padding(.top, 6)
                }
                HStack(alignment: .bottom, spacing: 4) {
                    // The Mac: Return sends; Shift-Return (or Option-Return) starts a new line.
                    if terminal && !Theme.selected.isCode {
                        Text("❯").font(terminalFont)
                            .foregroundStyle(terminalAccent)
                            .padding(.vertical, 7)
                    }
                    ComposerDraftField(input: input, drafts: drafts, sessionId: sessionId) { draft in
                        MessageField(placeholder: "Reply to \(agent)…", text: draft, lines: 1...8,
                                     focus: $focused, onReturn: { if canSend { send() } },
                                     autoFocusRequest: focusRequest, isComposer: true, inputFocused: $inputFocused,
                                     previousAgent: focusBlocked ? nil : previousAgent, nextAgent: focusBlocked ? nil : nextAgent, codePrompt: true,
                                     promptTint: codeTint)
                    }
                        .padding(.vertical, 7)
                        .disabled(status == .done)
                        .onAppear {
                            if text.isEmpty { text = drafts.text(for: sessionId) }
                            registerRecallEditor()
                            if let incoming = prefill {
                                text = AskAnother.prefilled(incoming, draft: text)
                                focused = true
                                prefill = nil
                            }
                            if (status == .working || status == .needsApproval) && isEmpty {
                                stopArmedAt = .distantPast
                                stopReady = true
                            }
                        }
                        .onChange(of: status) { old, new in
                            let wasActive = old == .working || old == .needsApproval
                            let isActive = new == .working || new == .needsApproval
                            if isActive && !wasActive && isEmpty {
                                armStopDelay()
                            } else if !isActive {
                                disarmStop()
                            }
                        }
                        .onChange(of: isEmpty) { _, empty in
                            if !empty {
                                disarmStop()
                            } else if status == .working || status == .needsApproval {
                                armStopDelay()
                            }
                        }
                        .onDisappear {
                            if let recallEditorID { drafts.unregisterEditor(recallEditorID, for: sessionId) }
                            sendingFor = nil
                            disarmStop()
                        }
                        .onChange(of: prefill) { _, incoming in
                            guard let incoming else { return }
                            text = AskAnother.prefilled(incoming, draft: text)
                            focused = true
                            prefill = nil
                        }
                        .onChange(of: sessionId) { previous, _ in
                            sendingFor = nil
                            takesTranscript = false
                            dictation?.stop()
                            beforeDictation = ""
                            text = drafts.text(for: sessionId)
                            if let recallEditorID { drafts.unregisterEditor(recallEditorID, for: previous) }
                            registerRecallEditor()
                        }
                }
                .padding(.horizontal, 12).padding(.top, 4)
                HStack(alignment: .center, spacing: 4) {
                    composerLeading
                    Spacer(minLength: 0)
                    composerTrailing
                }
                .padding(.horizontal, 6).padding(.bottom, 4)
            }
            // A tap anywhere in the box that isn't a control goes to the text field.
            .contentShape(RoundedRectangle(cornerRadius: Theme.Radius.composer, style: .continuous))
            .onTapGesture { if status != .done { focused = true } }
            .modifier(ComposerBox(fill: Theme.agentHint(terminal ? Theme.canvas : Theme.surface, codeTint, by: 0),
                                  radius: terminal && !Theme.selected.isCode ? 0 : Theme.Radius.composer))
            .frame(maxWidth: terminal ? .infinity : Theme.readingWidth)
            .frame(maxWidth: .infinity)
        }
        // Keyboard down: sit right on the home-bar area (it already leaves room); keyboard
        // up: keep a little air above the keys.
        .padding(.horizontal, Theme.Spacing.md).padding(.top, 4).padding(.bottom, focused ? 8 : 0)
        .background(Theme.band)
        .onChange(of: dictation?.transcript) { _, transcript in
            if takesTranscript, let transcript, isDictating || !transcript.isEmpty {
                text = beforeDictation + transcript
            }
        }
        // Typing takes over from walk mode for this message.
        .onChange(of: focused || inputFocused) { _, f in if f { walk?.takeOver() } }
        .onChange(of: walk?.request) { _, r in
            switch r?.action {
            case .listen:
                // You're typing: that's yours, not the microphone's.
                if focused || inputFocused {
                    walk?.takeOver()
                    return
                }
                beforeDictation = text.isEmpty || text.hasSuffix(" ") ? text : text + " "
                takesTranscript = true
                Task {
                    guard walk?.request == r, walk?.phase == .listening else { return }
                    await dictation?.start(walkMode: true)
                }
            case .send:
                send()
            case .discard:
                takesTranscript = false
                text = beforeDictation
            case nil:
                break
            }
        }
        .onChange(of: dictation?.state) { _, s in
            switch s {
            case .denied: connection.lastError = "Allow Microphone and Speech Recognition for Styrman in Settings to dictate."
            case .unavailable: connection.lastError = "Dictation isn't available right now."
            default: break
            }
        }
        .onDisappear {
            dictation?.stop()
            #if targetEnvironment(macCatalyst)
            MacImagePaste.unregister(id: pasteToken)
            #endif
        }
        #if targetEnvironment(macCatalyst)
        // ⌘V with an image on the pasteboard attaches it as PNG (text still goes to the TextField).
        .onAppear { syncImagePaste() }
        .onChange(of: status) { _, _ in syncImagePaste() }
        #endif
        .photosPicker(isPresented: $pickingPhotos, selection: $photoItems, maxSelectionCount: 5,
                      matching: .any(of: [.images, .videos]))
        .onChange(of: photoItems) { _, items in
            guard !items.isEmpty else { return }
            photoItems = []
            importPhotos(items)
        }
        .fileImporter(isPresented: $pickingFiles, allowedContentTypes: [.item], allowsMultipleSelection: true, onCompletion: importFiles)
    }

    private func importPhotos(_ items: [PhotosPickerItem]) {
        let selection = items.map { item in
            (item: item, isMovie: item.supportedContentTypes.contains { $0.conforms(to: .movie) })
        }
        let hasMovie = selection.contains { $0.isMovie }
        if hasMovie {
            guard !preparingAttachments else { return }
            drafts.setPreparingAttachments(true, for: sessionId)
        }
        // The task keeps adding to this session's draft if the user switches away.
        Task {
            defer { if hasMovie { drafts.setPreparingAttachments(false, for: sessionId) } }
            var errors: [String] = []
            var failedPhotos = 0
            for (item, isMovie) in selection {
                if isMovie {
                    do {
                        guard let source = try await item.loadTransferable(type: AttachmentMovie.self) else {
                            throw CocoaError(.fileReadUnknown)
                        }
                        let (file, duration) = try await source.exportRecording()
                        let name = Self.unique(AttachmentMovie.recordingName, in: attachments)
                        attachments.append(Attachment(name: name, movie: file, duration: duration))
                    } catch {
                        let message = (error as? AttachmentMovie.ExportFailure)?.localizedDescription
                            ?? "Couldn't prepare that video. Check that it has downloaded from iCloud."
                        if !errors.contains(message) { errors.append(message) }
                    }
                } else {
                    guard let data = try? await item.loadTransferable(type: Data.self),
                          let jpeg = Self.photoJPEG(data) else { failedPhotos += 1; continue }
                    attachments.append(Attachment(name: Self.unique("photo.jpg", in: attachments), data: jpeg, isImage: true))
                }
            }
            if failedPhotos > 0 {
                errors.append(failedPhotos == 1 ? "Couldn't load that photo (is it still downloading from iCloud?)."
                              : "Couldn't load \(failedPhotos) of the photos (are they still downloading from iCloud?).")
            }
            if !errors.isEmpty { connection.lastError = errors.joined(separator: "\n") }
        }
    }

    private func importFiles(_ result: Result<[URL], Error>) {
        guard case .success(let urls) = result else { return }
        for url in urls.prefix(5) {
            let scoped = url.startAccessingSecurityScopedResource()
            defer { if scoped { url.stopAccessingSecurityScopedResource() } }
            guard let data = try? Data(contentsOf: url) else { continue }
            let image = ["png", "jpg", "jpeg", "gif", "webp", "heic"].contains(url.pathExtension.lowercased())
            attachments.append(Attachment(name: Self.unique(url.lastPathComponent, in: attachments), data: data, isImage: image))
        }
    }
}

/// The message box's own surface. Classic: a filled box with a line round it. A look
/// with glass: it floats (the square box of the terminal style on Standard stays as it is).
private struct ComposerBox: ViewModifier {
    let fill: Color
    let radius: CGFloat

    @ViewBuilder
    func body(content: Content) -> some View {
        let shape = RoundedRectangle(cornerRadius: radius, style: .continuous)
        if radius > 0, Theme.tokens?.glass == true {
            content.floatingSurface(.regularMaterial, in: shape)
        } else {
            content
                .background(fill, in: shape)
                .overlay(shape.strokeBorder(Theme.border, lineWidth: 1))
        }
    }
}

private struct FollowUpPreview: View {
    let draft: FollowUpDraft
    var send: (() -> Void)? = nil
    var edit: (() -> Void)? = nil
    let discard: () -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            Label(draft.ready?.outcome.title ?? "Follow-up prepared", systemImage: "text.bubble")
                .font(.caption.weight(.medium))
                .foregroundStyle(.secondary)
            if !draft.text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                ViewThatFits(in: .vertical) {
                    draftText
                    ScrollView { draftText }
                }
                .frame(maxHeight: 100)
            }
            if !draft.attachmentPaths.isEmpty {
                AttachedFilesRow(files: draft.attachmentPaths.map(AttachedFiles.displayName))
            }
            ViewThatFits(in: .horizontal) {
                HStack(spacing: 12) { actions }
                VStack(alignment: .leading, spacing: 8) { actions }
            }
            .font(.footnote.weight(.medium))
            .buttonStyle(.borderless)
        }
        .padding(8)
        .background(.quaternary.opacity(0.5), in: RoundedRectangle(cornerRadius: Theme.Radius.control))
    }

    private var draftText: some View {
        Text(verbatim: draft.text)
            .font(.callout)
            .fixedSize(horizontal: false, vertical: true)
            .frame(maxWidth: .infinity, alignment: .leading)
            .textSelection(.enabled)
    }

    @ViewBuilder private var actions: some View {
        if draft.ready != nil {
            Button("Send") { send?() }
                .disabled(send == nil)
                .accessibilityLabel("Send follow-up")
            Button("Edit") { edit?() }
                .disabled(edit == nil)
                .accessibilityLabel("Edit follow-up")
        }
        Button("Discard", role: .destructive, action: discard)
            .accessibilityLabel("Discard follow-up")
    }
}

extension Composer {
    /// A name no other attachment has (they're saved side by side on the Mac):
    /// "photo.jpg", "photo-2.jpg", …
    static func unique(_ name: String, in attachments: [Attachment]) -> String {
        let taken = Set(attachments.map(\.name))
        guard taken.contains(name) || name == "photo.jpg" else { return name }
        let ext = (name as NSString).pathExtension
        let base = (name as NSString).deletingPathExtension
        var n = name == "photo.jpg" && !taken.contains(name) ? 1 : 2
        while true {
            let candidate = n == 1 ? name : "\(base)-\(n)" + (ext.isEmpty ? "" : ".\(ext)")
            if !taken.contains(candidate) { return candidate }
            n += 1
        }
    }

    /// A photo as JPEG (HEIC isn't readable by every agent), at most 2048 px on its
    /// longest side: plenty for an agent, and quick to send.
    static func photoJPEG(_ data: Data) -> Data? {
        guard let image = UIImage(data: data) else { return nil }
        let longest = max(image.size.width, image.size.height) * image.scale
        guard longest > 2048 else { return image.jpegData(compressionQuality: 0.85) }
        let factor = 2048 / longest
        let size = CGSize(width: image.size.width * image.scale * factor, height: image.size.height * image.scale * factor)
        let format = UIGraphicsImageRendererFormat()
        format.scale = 1
        let scaled = UIGraphicsImageRenderer(size: size, format: format).image { _ in
            image.draw(in: CGRect(origin: .zero, size: size))
        }
        return scaled.jpegData(compressionQuality: 0.85)
    }

    #if targetEnvironment(macCatalyst)
    private func syncImagePaste() {
        if status == .done {
            MacImagePaste.unregister(id: pasteToken)
        } else {
            MacImagePaste.register(id: pasteToken) { images in
                let base = MacImagePaste.baseName(at: .now)
                for image in images {
                    guard let png = image.pngData() else { continue }
                    let name = Self.unique(base, in: attachments)
                    attachments.append(Attachment(name: name, data: png, isImage: true))
                }
            }
        }
    }
    #endif
}

extension AttachmentMovie: Transferable {
    static let recordingName = "recording.mp4"
    static let maxRecordingBytes = 25 * 1024 * 1024

    static var transferRepresentation: some TransferRepresentation {
        FileRepresentation(importedContentType: .movie) { received in
            // Photos can remove the provided file as soon as the import closure returns.
            let ext = received.file.pathExtension
            let source = try AttachmentMovie(fileExtension: ext.isEmpty ? "mov" : ext)
            try FileManager.default.copyItem(at: received.file, to: source.url)
            return source
        }
    }

    func exportRecording() async throws -> (AttachmentMovie, Double?) {
        let asset = AVURLAsset(url: url)
        let seconds = (try? await asset.load(.duration))?.seconds
        let duration = seconds.flatMap { $0.isFinite && $0 > 0 ? $0 : nil }
        try Task.checkCancellation()
        guard let exporter = AVAssetExportSession(asset: asset, presetName: AVAssetExportPreset960x540) else {
            throw CocoaError(.fileWriteUnknown)
        }
        let output = try AttachmentMovie(fileExtension: "mp4")
        try await exporter.export(to: output.url, as: .mp4)
        guard let bytes = try output.url.resourceValues(forKeys: [.fileSizeKey]).fileSize else {
            throw CocoaError(.fileReadUnknown)
        }
        if bytes > Self.maxRecordingBytes { throw ExportFailure.tooLarge(bytes: bytes, duration: duration) }
        return (output, duration)
    }

    enum ExportFailure: LocalizedError {
        case tooLarge(bytes: Int, duration: Double?)

        var errorDescription: String? {
            switch self {
            case .tooLarge(let bytes, let duration):
                guard let duration else { return "Video too large after compression. Trim it and try again." }
                let estimate = max(1, (duration * Double(AttachmentMovie.maxRecordingBytes) / Double(bytes)).rounded(.down))
                return "Video too long: max about \(estimate.formatted(.number.grouping(.never))) s. Trim it and try again."
            }
        }
    }
}

private struct AttachmentChip: View {
    let attachment: Attachment
    let remove: () -> Void
    var body: some View {
        HStack(spacing: 6) {
            if attachment.isImage, case .data(let data) = attachment.content, let img = UIImage(data: data) {
                Image(uiImage: img).resizable().scaledToFill()
                    .frame(width: 30, height: 30).clipShape(RoundedRectangle(cornerRadius: 6))
            } else {
                Image(systemName: Attachment.isVideo(attachment.name) ? "film" : "doc")
                    .frame(width: 30, height: 30)
                    .background(Color(.tertiarySystemFill), in: RoundedRectangle(cornerRadius: 6))
            }
            Text(attachment.name).font(.caption).lineLimit(1).frame(maxWidth: 120)
            if let seconds = attachment.duration {
                Text(Duration.seconds(seconds).formatted(.time(pattern: .minuteSecond)))
                    .font(.caption).monospacedDigit().foregroundStyle(.secondary)
            }
            Button(action: remove) { Image(systemName: "xmark.circle.fill").foregroundStyle(.secondary) }
                .buttonStyle(.plain)
                .accessibilityLabel("Remove \(attachment.name)")
        }
        .padding(.leading, 4).padding(.trailing, 8).padding(.vertical, 4)
        .background(Theme.surface, in: Capsule())
    }
}

/// Files that went with a message, as small chips.
struct AttachedFilesRow: View {
    let files: [String]

    var body: some View {
        ViewThatFits(in: .horizontal) {
            chips.fixedSize(horizontal: true, vertical: false)
            ScrollView(.horizontal, showsIndicators: false) { chips }
        }
    }

    private var chips: some View {
        HStack(spacing: 6) {
            ForEach(Array(files.enumerated()), id: \.offset) { _, f in
                AttachedFileChip(name: f)
            }
        }
    }
}

private struct AttachedFileChip: View {
    let name: String

    var body: some View {
        let image = ["png", "jpg", "jpeg", "gif", "webp", "heic"].contains((name as NSString).pathExtension.lowercased())
        Label(name, systemImage: image ? "photo" : Attachment.isVideo(name) ? "film" : "doc")
            .font(.caption)
            .lineLimit(1)
            .padding(.horizontal, 8).padding(.vertical, 4)
            .background(Color(.tertiarySystemFill), in: Capsule())
    }
}

struct PendingPromptRow: View {
    let prompt: SessionTimeline.PendingPrompt
    /// Send it again (nil while disconnected).
    var retry: (() -> Void)?
    var recall: (() -> Void)? = nil
    var agent: AgentKind = .unknown
    var menuOpen = false
    /// A question card is open, and this message could not answer it.
    var questionOpen = false
    var typeNow: ((Bool) -> Void)? = nil
    @State private var confirmTypeNow = false
    let dismiss: () -> Void
    @Environment(\.terminalLook) private var terminal

    var body: some View {
        Group {
            if terminal {
                terminalBubble
            } else {
                bubble
            }
        }
        .alert("A menu is open in the terminal. Type anyway?", isPresented: $confirmTypeNow) {
            Button("Cancel", role: .cancel) {}
            Button("Type now") { typeNow?(true) }
        }
    }

    private var terminalBubble: some View {
        // As it will show once the agent has it, dimmed, with its status under it.
        VStack(alignment: .leading, spacing: 4) {
            TerminalUserRow(text: AttachedFiles.split(prompt.text)?.text ?? prompt.text,
                            files: AttachedFiles.split(prompt.text)?.files, fromPhone: true, agent: agent)
                .opacity(0.7)
            status(alignment: .leading)
        }
    }

    private var bubble: some View {
        let theme = Theme.selected
        return HStack {
            Spacer(minLength: 56)
            VStack(alignment: .trailing, spacing: 4) {
                if let files = AttachedFiles.split(prompt.text)?.files, !files.isEmpty { AttachedFilesRow(files: files) }
                let shown = AttachedFiles.split(prompt.text)?.text ?? prompt.text
                if ReviewMessage.isReview(shown) {
                    ReplyText(raw: shown, ownPrompt: true)
                        .opacity(0.75)
                        .padding(.horizontal, 16).padding(.vertical, 11)
                        .background(Theme.bubble.opacity(0.6), in: RoundedRectangle(cornerRadius: Theme.Radius.composer, style: .continuous))
                        .overlay(RoundedRectangle(cornerRadius: Theme.Radius.composer, style: .continuous)
                            .strokeBorder(Theme.selected.isCode ? Theme.border : Theme.hairline,
                                          style: StrokeStyle(lineWidth: 1, dash: theme.isCode ? [] : [4, 3])))
                } else if !shown.isEmpty {
                    Text(theme.promptPrefix + shown)
                        .textSelection(.enabled)
                        .foregroundStyle(Theme.ownMessage.opacity(0.75))
                        .padding(.horizontal, 16).padding(.vertical, 11)
                        .background(Theme.bubble.opacity(0.6), in: RoundedRectangle(cornerRadius: Theme.Radius.composer, style: .continuous))
                        .overlay(RoundedRectangle(cornerRadius: Theme.Radius.composer, style: .continuous)
                            .strokeBorder(Theme.selected.isCode ? Theme.border : Theme.hairline,
                                          style: StrokeStyle(lineWidth: 1, dash: theme.isCode ? [] : [4, 3])))
                }
                status(alignment: .trailing)
            }
        }
    }

    /// Where it is ("Sending…", "Queued on Mac", …) and what to do if it's stuck.
    private func status(alignment: HorizontalAlignment) -> some View {
            VStack(alignment: alignment, spacing: 4) {
                Text(prompt.statusLabel).font(.caption2)
                    .foregroundStyle(prompt.failed != nil ? AnyShapeStyle(Theme.attention) : AnyShapeStyle(.secondary))
                    .multilineTextAlignment(alignment == .leading ? .leading : .trailing)
                if prompt.recallRefused {
                    RecallCopyActions(text: prompt.text, dismiss: dismiss)
                } else if let reason = prompt.recallFailure {
                    Text(reason).font(.caption2).foregroundStyle(Theme.attention)
                }
                if let reason = prompt.waitingReason(menuOpen: menuOpen, questionOpen: questionOpen) {
                    Text(reason).font(.caption2).foregroundStyle(.secondary)
                }
                if let typeNow, let action = prompt.typeNowAction(allowed: true, menuOpen: menuOpen) {
                    Button("Type now") {
                        switch action {
                        case .send: typeNow(false)
                        case .confirmMenu: confirmTypeNow = true
                        }
                    }
                    .font(.footnote)
                }
                if let recall {
                    Button("Recall", action: recall)
                        .font(.footnote)
                        .disabled(prompt.recalling)
                }
                // Re-checked every 15 s, so a bubble that stays gets its Dismiss.
                TimelineView(.periodic(from: .now, by: 15)) { _ in
                    if prompt.stale && !prompt.unconfirmed && prompt.failed == nil {
                        Button("Dismiss", action: dismiss).font(.footnote)
                    }
                }
                if prompt.reviewBatch != nil || prompt.unconfirmed || prompt.failed != nil || prompt.outbox {
                    HStack(spacing: 14) {
                        if let retry, !prompt.outbox { Button("Retry", action: retry).fontWeight(.semibold) }
                        Button("Copy") { UIPasteboard.general.string = prompt.text }
                        Button("Dismiss", action: dismiss)
                    }
                    .font(.footnote)
                }
            }
    }
}

/// Shown on the left like a reply would be, with the sending agent's colour.
struct AgentMessageRow: View {
    let message: AgentMessage
    var body: some View {
        let c = Theme.color(for: message.agent)
        VStack(alignment: .leading, spacing: 6) {
            HStack(spacing: 6) {
                AgentAvatar(agent: message.agent, size: 18)
                if !Theme.selected.isCode {
                    Text("From \(message.sender)").font(.caption.weight(.semibold)).foregroundStyle(c)
                }
                Image(systemName: "arrow.right").font(.caption2).foregroundStyle(.secondary)
            }
            ReplyText(raw: message.body, selectable: true)
        }
        .padding(12)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(c.opacity(0.10), in: RoundedRectangle(cornerRadius: Theme.selected.radius(14)))
        .overlay(RoundedRectangle(cornerRadius: Theme.selected.radius(14)).strokeBorder(Theme.selected.isCode ? Theme.border : c.opacity(0.35)))
        .overlay(alignment: .topLeading) {
            if Theme.selected.isCode { CodeBorderTitle(title: "From \(message.sender)") }
        }
    }
}


/// What the conversation shows: timeline items, with runs of tool calls grouped.
/// A run of steps, as the Claude app shows it: one quiet line. "Ran 3 commands,
/// read a file", a single step's description, or while one runs, "Running". Tap
/// for the steps, their commands and output.
struct StepsRow: View, Equatable {
    let tools: [ToolItem]
    let cwd: String?
    @State private var open = false

    nonisolated static func == (a: Self, b: Self) -> Bool {
        a.cwd == b.cwd && a.tools == b.tools
    }

    var body: some View {
        let running = tools.last.map { $0.status == .pending || $0.status == .running } ?? false
        let failed = tools.filter { $0.status == .failed }.count
        Button { open = true } label: {
            HStack(spacing: 8) {
                Group {
                    if tools.count > 1 && !running {
                        Image(systemName: "list.bullet").font(.footnote)
                    } else {
                        StepIcon(kind: (tools.last ?? tools[0]).tool.kind)
                    }
                }
                .frame(width: 18)
                if running {
                    Shimmer(text: Self.doing((tools.last ?? tools[0]).tool.kind), color: .secondary)
                        .lineLimit(1)
                } else {
                    Text(tools.count == 1 ? Self.title(tools[0], cwd: cwd) : Self.summary(tools))
                        .lineLimit(1).truncationMode(.tail)
                    if tools.count == 1, tools[0].tool.kind == .edit, let diffs = FileDiff.from(tools[0].tool) {
                        DiffCounts(diffs: diffs)
                    }
                    if failed > 0 {
                        Image(systemName: "exclamationmark.triangle").font(.caption).foregroundStyle(Theme.warning)
                    }
                }
                Image(systemName: "chevron.right").font(.caption2.weight(.medium)).foregroundStyle(.tertiary)
                Spacer(minLength: 0)
            }
            .font(.footnote)
            .foregroundStyle(Theme.textSecondary)
            .frame(maxWidth: .infinity, alignment: .leading)
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityHint("Shows the steps, their commands and output")
        .conversationSheet(isPresented: $open) {
            if tools.count == 1 {
                ToolDetailView(item: tools[0], title: displayTitle(tools[0].tool, cwd: cwd))
            } else {
                StepsSheet(tools: tools, cwd: cwd)
            }
        }
    }

    /// What one step says: Claude's description of a command ("Run the parser
    /// tests"), else the command or the tool's title.
    static func title(_ t: ToolItem, cwd: String?) -> String {
        (t.tool.kind == .execute ? t.tool.input["description"]?.string : nil) ?? displayTitle(t.tool, cwd: cwd)
    }

    /// A step in progress: "Running", "Reading", …
    static func doing(_ kind: ToolKind) -> String {
        switch kind {
        case .execute: "Running"
        case .read: "Reading"
        case .edit: "Editing"
        case .delete: "Deleting"
        case .move: "Moving"
        case .search: "Searching"
        case .fetch: "Fetching"
        case .think: "Planning"
        case .mcp, .other: "Working"
        }
    }

    /// "Ran 3 commands, read a file (1 failed)", kinds in the order they came.
    static func summary(_ tools: [ToolItem]) -> String {
        var order: [String] = []
        var counts: [String: Int] = [:]
        for t in tools {
            let key: String = switch t.tool.kind {
            case .execute: "ran|command|commands"
            case .read: "read|file|files"
            case .edit: "edited|file|files"
            case .delete: "deleted|file|files"
            case .move: "moved|file|files"
            case .search: "searched|time|times"
            case .fetch: "fetched|page|pages"
            case .think: "updated|plan|plans"
            case .mcp, .other: "used|tool|tools"
            }
            if counts[key] == nil { order.append(key) }
            counts[key, default: 0] += 1
        }
        var text = order.map { key in
            let w = key.split(separator: "|").map(String.init)
            let n = counts[key]!
            if w[1] == "time" { return n == 1 ? "searched once" : "searched \(n) times" }
            if w[1] == "plan" { return "updated the plan" }
            return n == 1 ? "\(w[0]) a \(w[1])" : "\(w[0]) \(n) \(w[2])"
        }.joined(separator: ", ")
        let failed = tools.filter { $0.status == .failed }.count
        if failed > 0 { text += " (\(failed) failed)" }
        return text.prefix(1).uppercased() + text.dropFirst()
    }
}

/// The steps of a run, as the Claude app lists them: one under another, joined by a
/// thin line, each opening in place to its command and output.
struct StepsSheet: View {
    let tools: [ToolItem]
    let cwd: String?
    @Environment(\.dismiss) private var dismiss

    var body: some View {
        NavigationStack {
            ScrollView {
                VStack(spacing: 0) {
                    ForEach(Array(tools.enumerated()), id: \.offset) { i, t in
                        StepEntry(item: t, cwd: cwd, last: i == tools.count - 1)
                    }
                }
                .padding(16)
            }
            .navigationTitle(StepsRow.summary(tools))
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .topBarLeading) {
                    Button { dismiss() } label: { Image(systemName: "xmark") }.accessibilityLabel("Close")
                }
            }
        }
        .presentationDetents([.medium, .large])
        .presentationDragIndicator(.visible)
    }
}

/// One step in a run's list: its icon on the line, what it did, and a chevron that
/// opens it.
struct StepEntry: View {
    let item: ToolItem
    let cwd: String?
    let last: Bool
    /// The live panel under the working line: footnote-sized, as the "Ran N commands" row.
    var compact = false
    @State private var open = false

    var body: some View {
        HStack(alignment: .top, spacing: 12) {
            VStack(spacing: 6) {
                StepIcon(kind: item.tool.kind).frame(height: 22)
                if !last {
                    Rectangle().fill(Color.secondary.opacity(0.3)).frame(width: 1).frame(maxHeight: .infinity)
                }
            }
            .frame(width: 22)
            VStack(alignment: .leading, spacing: 12) {
                Button { withAnimation(.snappy) { open.toggle() } } label: {
                    HStack(alignment: .firstTextBaseline, spacing: 8) {
                        Text(StepsRow.title(item, cwd: cwd))
                            .font(compact ? .footnote : nil)
                            .lineLimit(open ? nil : 1)
                            .frame(maxWidth: .infinity, alignment: .leading)
                        if item.status == .failed {
                            Image(systemName: "exclamationmark.triangle").font(.caption).foregroundStyle(Theme.warning)
                        } else if item.status == .running || item.status == .pending {
                            ProgressView().controlSize(.mini)
                        }
                        Image(systemName: "chevron.right")
                            .font(compact ? .caption2.weight(.medium) : .caption.weight(.semibold))
                            .foregroundStyle(.secondary)
                            .rotationEffect(.degrees(open ? 90 : 0))
                    }
                    .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                if open {
                    StepDetail(item: item, title: displayTitle(item.tool, cwd: cwd), heading: false)
                        .transition(.opacity)
                }
            }
            .padding(.bottom, last ? 0 : 22)
        }
    }
}

/// A step's mark: `>_` for a command, the tool's symbol otherwise.
struct StepIcon: View {
    let kind: ToolKind
    var body: some View {
        Group {
            if kind == .execute {
                Text(">_").font(.system(.footnote, design: .monospaced).weight(.semibold))
                    .lineLimit(1).fixedSize()
            } else {
                Image(systemName: Theme.symbol(for: kind)).font(.footnote)
            }
        }
        .foregroundStyle(.secondary)
    }
}

/// Text with a lighter band passing over it, as the Claude app draws what's in progress.
struct Shimmer: View {
    let text: String
    var color: Color
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @State private var sweep = false

    var body: some View {
        if reduceMotion {
            Text(text).foregroundStyle(color)
        } else {
            // GPU-composited gradient mask instead of rebuilding per-character
            // AttributedStrings on a 20 Hz TimelineView.
            Text(text)
                .foregroundStyle(color)
                .overlay {
                    GeometryReader { geo in
                        let w = max(geo.size.width, 40)
                        LinearGradient(
                            colors: [.clear, .white.opacity(0.55), .clear],
                            startPoint: .leading,
                            endPoint: .trailing
                        )
                        .frame(width: w * 0.45)
                        .offset(x: sweep ? w * 1.15 : -w * 0.6)
                    }
                    .blendMode(.sourceAtop)
                    .allowsHitTesting(false)
                }
                .compositingGroup()
                .onAppear {
                    withAnimation(.linear(duration: 1.8).repeatForever(autoreverses: false)) {
                        sweep = true
                    }
                }
        }
    }
}

/// The conversation canvas with a faint agent tint in Code.
struct SessionBackground: View {
    let codeAgentTint: Color?
    var body: some View {
        ZStack(alignment: .top) {
            Theme.agentHint(Theme.canvas, codeAgentTint, by: Theme.codeConversationTint)
        }
        .ignoresSafeArea()
    }
}

/// The reply the agent is writing right now, as its terminal shows it: plain text
/// that grows, with a blinking cursor. The real message replaces it when it's done.
/// Where the conversation is scrolled: near its end or not, and how tall it is.
struct ScrollSpot: Equatable {
    var near: Bool
    var atEnd: Bool
    var height: CGFloat
    var offset: CGFloat = 0
}

/// Whether a touch left the conversation following its end: it began at the end and
/// the content offset never went up by more than a few points (content growing below
/// the viewport must not count as the user scrolling away). A class held in @State:
/// it changes on every scroll frame and must not redraw the session view.
final class GesturePin {
    var lastOffset: CGFloat = 0
    private var atBottomAtStart = false
    private var startOffset: CGFloat = 0
    private var movedUp = false
    private var active = false

    var holdsBottom: Bool { active && atBottomAtStart && !movedUp }

    func begin(atBottom: Bool, offset: CGFloat) {
        active = true; atBottomAtStart = atBottom; startOffset = offset; movedUp = false
    }

    func moved(offset: CGFloat) {
        if active, offset < startOffset - 4 { movedUp = true }
    }

    /// The gesture ended: true when it should re-pin to the end.
    func end() -> Bool {
        let pin = holdsBottom
        active = false; atBottomAtStart = false; movedUp = false
        return pin
    }
}

/// The last conversation slot, after messages and pending prompts.
struct ConversationWorkingFooter: View {
    let timeline: SessionTimeline
    let agent: AgentKind
    let cwd: String?
    let working: Bool

    var body: some View {
        TimelineView(.explicit(timeline.staleDates(after: .now))) { ctx in
            let count = timeline.running(at: ctx.date).count
            if working || count > 0 {
                // Code's wide monospaced text left the working phrase a narrow, wrapped
                // column beside the link; there the link goes on its own line instead.
                let layout = Theme.selected.isCode
                    ? AnyLayout(VStackLayout(alignment: .leading, spacing: 4))
                    : AnyLayout(HStackLayout(alignment: .firstTextBaseline, spacing: 8))
                layout {
                    if working {
                        WorkingRow(status: timeline.status, since: timeline.statusAt,
                                   thinkingSince: timeline.thinkingSince, agent: agent,
                                   timeline: timeline, cwd: cwd).id("status")
                    }
                    if count > 0 {
                        RunningTasksLink(timeline: timeline, cwd: cwd, count: count)
                            .layoutPriority(1)
                            .id("tasks")
                    }
                }
                .padding(.top, working ? 0 : 4)
                .frame(maxWidth: .infinity, alignment: .leading)
            }
        }
    }
}

/// While the agent works, as the Claude app shows it: a little spinner and the
/// word Claude picked ("Brewing…") in its colour; while it thinks, or just after,
/// how long it's been ("26s · still thinking…", "22s · thought for 1s").
struct WorkingRow: View {
    var status: WorkStatus? = nil
    var since = Date()
    var thinkingSince: Date? = nil
    let agent: AgentKind
    /// With it, the line says what the agent is doing (its step, its reasoning, its
    /// to-dos) and a tap opens the details in place. Without, the sailing word only.
    var timeline: SessionTimeline? = nil
    var cwd: String? = nil

    var body: some View {
        if let timeline {
            // Reads only the activity: a streamed token redraws this small view, not the conversation.
            let a = timeline.activity
            let text = ActivityText.line(todos: a.todos, stepTool: a.stepTool, thought: a.thought,
                                         thoughtIsLatest: a.thoughtIsLatest, cwd: cwd)
            ActivityExpander(timeline: timeline, cwd: cwd,
                             accessibilityLine: "\(agent.displayName) is working" + (text.map { ": \($0)" } ?? "")) {
                line(text)
            } row: { item, last in
                StepEntry(item: item, cwd: cwd, last: last, compact: true)
            }
        } else {
            line(nil)
        }
    }

    private func line(_ activity: String?) -> some View {
        let tint = Theme.color(for: agent)
        return HStack(spacing: 8) {
            WorkingHelm(color: tint).frame(width: 18)
            TimelineView(.periodic(from: .now, by: 1)) { ctx in
                let context = Self.thinkingNote(status, thinkingFor: thinkingSince.map { ctx.date.timeIntervalSince($0) })
                let elapsed = status?.elapsedSecs.map {
                    WorkStatus.duration($0 + max(0, Int(ctx.date.timeIntervalSince(since))))
                }
                let phrase = activity ?? (context == nil || elapsed == nil ? Seaway.label(status?.label) : nil)
                HStack(spacing: 0) {
                    if let phrase {
                        Shimmer(text: phrase, color: tint).lineLimit(1)
                    }
                    if let elapsed {
                        let time = phrase == nil ? elapsed : " · \(elapsed)"
                        Text(time)
                            .foregroundStyle(phrase == nil ? Color.secondary : Theme.textSecondary)
                            .monospacedDigit()
                            .lineLimit(1)
                            .layoutPriority(1)
                        if let context {
                            Text(" · \(context)")
                                .foregroundStyle(phrase == nil ? Color.secondary : Theme.textSecondary)
                                .monospacedDigit()
                                .lineLimit(1)
                        }
                    }
                }
            }
        }
        .font(.subheadline)
        .frame(maxWidth: .infinity, alignment: .leading)
        .accessibilityElement(children: .ignore)
        .accessibilityLabel("\(agent.displayName) is working")
    }

    /// While it thinks or right after: "26s · still thinking…", "22s · thought for 1s".
    /// Nil otherwise (the word shows).
    static func timeLine(_ s: WorkStatus?, extra: Int, thinkingFor: TimeInterval?) -> String? {
        guard let secs = s?.elapsedSecs, let note = thinkingNote(s, thinkingFor: thinkingFor) else { return nil }
        let time = WorkStatus.duration(secs + max(0, extra))
        return "\(time) · \(note)"
    }

    private static func thinkingNote(_ status: WorkStatus?, thinkingFor: TimeInterval?) -> String? {
        if status?.thinking == true { return (thinkingFor ?? 0) >= 8 ? "still thinking…" : "thinking…" }
        if let note = status?.note, note.hasPrefix("thought for") { return note }
        return nil
    }
}

/// Sailing words for the working row, in place of an agent's playful spinner verb
/// ("Clauding…", "Sock-hopping…"). The same verb always gets the same word, so it
/// doesn't flicker; a longer label (a task's "Running the tests…") says something
/// real and stays.
enum Seaway {
    static let words = [
        "Steering", "Tacking", "Jibing", "Trimming the sails", "Easing the sheets", "Hauling in", "Reefing",
        "Shaking out a reef", "Hoisting sail", "Dousing the spinnaker", "Setting the jib", "Furling",
        "Taking soundings", "Plotting a course", "Charting", "Reading the chart", "Taking a bearing",
        "Shooting the sun", "Reading the stars", "Dead reckoning", "Checking the compass",
        "Logging the knots", "Swinging the lead", "Coiling lines", "Splicing", "Whipping a rope end",
        "Tying a bowline", "Belaying", "Making fast", "Casting off", "Weighing anchor", "Dropping anchor",
        "Kedging", "Warping out", "Heaving to", "Holding course", "Keeping watch", "Standing the dog watch",
        "Ringing eight bells", "Making way", "Beating to windward", "Close-hauled", "Reaching",
        "Running before the wind", "Wing on wing", "Rounding the mark", "Riding the swell",
        "Catching the tide", "Waiting for the tide", "Crossing the bar", "Clearing the headland",
        "Threading the channel", "Following the leading lights", "Giving way", "Hailing a passing ship",
        "Raising the burgee", "Signalling with flags", "Scrubbing the deck", "Swabbing the deck", "Bailing",
        "Pumping the bilge", "Tarring the seams", "Caulking", "Mending sails", "Polishing the brass",
        "Stowing the gear", "Lashing down", "Battening the hatches", "Checking the rigging",
        "Climbing the ratlines", "Up in the crow's nest", "Spotting land", "Sighting a lighthouse",
        "Spotting dolphins", "Feeding the gulls", "Fishing off the stern", "Brewing ship's coffee",
        "Stirring the galley pot", "Sharing a tot", "Singing a shanty", "Spinning a yarn", "Tying knots",
        "Sailing by the lee", "Hove to for a think", "Coming about", "Bearing away", "Luffing up", "Pinching",
        "Surfing a wave", "Ghosting along", "Drifting on the current", "Setting the storm jib",
        "Riding out a squall", "Reading the clouds", "Feeling the wind shift", "Checking the barometer",
        "Listening to the shipping forecast", "Trimming the ballast", "Rowing ashore", "Paddling",
        "Mooring up", "Picking up a buoy", "Rafting up", "Entering the harbour", "Docking",
        "Setting the anchor watch", "Drying the oilskins", "Taking a reef in", "Lowering the dinghy",
        "Sculling", "Inspecting the hull", "Polishing the binnacle", "Calling the helm",
        "Adjusting the trim tab", "Watching the telltales", "Counting the waves", "Sounding the foghorn",
        "Ringing the ship's bell", "Checking the tide tables", "Navigating by moonlight", "Sailing home",
    ]

    nonisolated static func label(_ agent: String?) -> String {
        let raw = (agent ?? "").trimmingCharacters(in: .whitespaces)
        let word = raw.trimmingCharacters(in: CharacterSet(charactersIn: "….").union(.whitespaces))
        guard !word.isEmpty else { return "Under way…" }
        // One word (hyphens allowed): the agent's whimsy. More: real words, kept.
        guard !word.contains(" ") else { return raw }
        // A stable pick (Swift's hashValue changes per launch): FNV-1a, which mixes
        // every letter in whatever the list's length (djb2's ×33 didn't with 121 words).
        let h = word.lowercased().unicodeScalars.reduce(UInt64(0xcbf29ce484222325)) {
            ($0 ^ UInt64($1.value)) &* 0x100000001b3
        }
        return words[Int(h % UInt64(words.count))] + "…"
    }
}

/// A ship's wheel (Styrman's logo) in the agent's colour, steered: swung back and
/// forth in uneven corrections, the way a helmsman holds a course. Still when
/// Reduce Motion is on.
struct WorkingHelm: View {
    let color: Color
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @ScaledMetric(relativeTo: .subheadline) private var size: CGFloat = 16

    /// The wheel's angle in degrees at time `t` (seconds): three swings whose periods
    /// don't divide each other, so the sum goes back and forth unevenly and never
    /// quite repeats, without randomness (the same moment draws the same everywhere).
    /// Stays within ±75°.
    nonisolated static func angle(at t: Double) -> Double {
        let tau = 2 * Double.pi
        return 45 * sin(tau * t / 3.1)
            + 20 * sin(tau * t / 1.7 + 1.3)
            + 10 * sin(tau * t / 0.9 + 2.1)
    }

    var body: some View {
        TimelineView(.animation(minimumInterval: 1 / 30, paused: reduceMotion)) { ctx in
            Canvas { g, size in
                let s = min(size.width, size.height) / 88 // the wheel spans r = 40, plus the handles' round caps
                g.translateBy(x: size.width / 2, y: size.height / 2)
                g.rotate(by: .degrees(reduceMotion ? 0 : Self.angle(at: ctx.date.timeIntervalSinceReferenceDate)))
                func ring(_ r: Double) -> Path {
                    Path(ellipseIn: CGRect(x: -r * s, y: -r * s, width: 2 * r * s, height: 2 * r * s))
                }
                let small = min(size.width, size.height) < 32
                var spokes = Path(), handles = Path()
                for k in 0..<8 {
                    let a = Double(k) * .pi / 4
                    let at = { (r: Double) in CGPoint(x: cos(a) * r * s, y: sin(a) * r * s) }
                    spokes.move(to: at(small ? 0 : 18.5)); spokes.addLine(to: at(33)) // through the rim
                    handles.move(to: at(34)); handles.addLine(to: at(40))
                }
                // At text size the logo's lines are hairlines: heavier there, and the
                // spokes meet in the middle (no hub ring).
                let w = small ? 1.6 : 1.0
                g.stroke(ring(26.5), with: .color(color), lineWidth: 4.5 * w * s)
                if !small { g.stroke(ring(17), with: .color(color), lineWidth: 3 * s) }
                g.stroke(spokes, with: .color(color), style: StrokeStyle(lineWidth: 3.2 * w * s, lineCap: .round))
                g.stroke(handles, with: .color(color), style: StrokeStyle(lineWidth: 6 * w * s, lineCap: .round))
            }
        }
        .frame(width: size, height: size)
        .accessibilityHidden(true)
    }
}

/// The agent's terminal on the Mac, live and read-only: what `styr` sees on screen.
/// Sized to fit the width; pinch to zoom.
struct TerminalSheet: View {
    @Environment(DaemonConnection.self) private var connection
    @Environment(\.dismiss) private var dismiss
    let sessionId: String
    let agent: AgentKind
    @AppStorage("liveTerminalFontSize") private var fontSize: Double = Self.defaultSize

    #if targetEnvironment(macCatalyst)
    private static let defaultSize: Double = 13
    #else
    private static let defaultSize: Double = 11
    #endif

    var body: some View {
        NavigationStack {
            Group {
                if connection.liveTerminals.contains(sessionId) {
                    LiveTerminal(sessionId: sessionId, fontSize: fontSize)
                        .padding(.horizontal, 4)
                        .toolbar {
                            ToolbarItemGroup(placement: .topBarLeading) {
                                Button { fontSize = max(7, fontSize - 1) } label: { Image(systemName: "textformat.size.smaller") }
                                    .accessibilityLabel("Smaller text")
                                Button { fontSize = min(24, fontSize + 1) } label: { Image(systemName: "textformat.size.larger") }
                                    .accessibilityLabel("Larger text")
                            }
                        }
                } else if let screen = connection.screens[sessionId] {
                    // A session started before the live terminal: its screen as text,
                    // answered with the key pad.
                    PlainScreen(text: screen.text, cols: screen.cols)
                        .safeAreaInset(edge: .top, spacing: 0) {
                            OldTerminalNote(sessionId: sessionId)
                        }
                        .safeAreaInset(edge: .bottom, spacing: 0) { TerminalKeys(sessionId: sessionId) }
                } else {
                    ProgressView("Asking the Mac for the screen…").tint(.white).foregroundStyle(.white)
                        .frame(maxWidth: .infinity, maxHeight: .infinity)
                }
            }
            .background(Color(red: 0.07, green: 0.07, blue: 0.08))
            .navigationTitle("Terminal")
            .navigationBarTitleDisplayMode(.inline)
            .toolbarColorScheme(.dark, for: .navigationBar)
            .toolbarBackground(.visible, for: .navigationBar)
            .toolbar { ToolbarItem(placement: .confirmationAction) { Button("Done") { dismiss() } } }
        }
        // Dark inside the sheet only (preferredColorScheme would darken the app behind it).
        .environment(\.colorScheme, .dark)
        .tint(Theme.color(for: agent))
        // Keep asking while it's open: the Mac stops sending 20 s after the last ask.
        .task {
            while !Task.isCancelled {
                connection.watchScreen(sessionId)
                try? await Task.sleep(for: .seconds(8))
            }
        }
    }
}

/// Over an old session's screen: why it's only a picture, and a way to the real thing.
private struct OldTerminalNote: View {
    @Environment(DaemonConnection.self) private var connection
    let sessionId: String
    @State private var asked = false

    var body: some View {
        let summary = connection.session(sessionId)
        let busy = summary?.status == .working || summary?.status == .needsApproval
        VStack(alignment: .leading, spacing: 8) {
            Label("This session started before Styrman's update, so this is a picture of its screen, answered with the keys below.",
                  systemImage: "info.circle")
                .font(.footnote).foregroundStyle(.secondary)
            if summary?.behind == true {
                Button {
                    asked = true
                    connection.reopenSession(sessionId)
                } label: {
                    Label(asked ? "Restarting…" : "Restart with live terminal", systemImage: "arrow.clockwise")
                        .font(.footnote.weight(.semibold))
                }
                .buttonStyle(.borderedProminent)
                .disabled(busy || asked)
                if busy {
                    Text("It's working: restart it once it's done.").font(.caption).foregroundStyle(.tertiary)
                }
            }
        }
        .padding(10)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(Color.white.opacity(0.06))
    }
}

/// At the top of a session whose agent was updated underneath it: why tool calls
/// may fail, and a way to resume the same conversation on the new version.
private struct AgentUpdatedNote: View {
    @Environment(DaemonConnection.self) private var connection
    let summary: SessionSummary
    @State private var asked = false

    var body: some View {
        let busy = summary.status == .working || summary.status == .needsApproval
        VStack(alignment: .leading, spacing: 8) {
            if summary.inTerminalWrapper {
                Label("\(summary.agent.displayName) was updated. Restart this session to keep working: it resumes the same conversation.",
                      systemImage: "arrow.triangle.2.circlepath")
                    .font(.footnote)
                Button {
                    asked = true
                    connection.reopenSession(summary.id)
                } label: {
                    Label(asked ? "Restarting…" : "Restart", systemImage: "arrow.clockwise")
                        .font(.footnote.weight(.semibold))
                }
                .buttonStyle(.borderedProminent)
                .disabled(busy || asked)
                if busy {
                    Text("Once it's done: it's working now.").font(.caption).foregroundStyle(.secondary)
                }
            } else {
                Label("\(summary.agent.displayName) was updated. Restart it from its terminal.",
                      systemImage: "arrow.triangle.2.circlepath")
                    .font(.footnote)
            }
        }
        .padding(10)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(.regularMaterial)
        .accessibilityIdentifier("agent-updated-note")
    }
}

/// The screen as plain text, as a session started before the live terminal sends it:
/// fitted to the width, pinch to zoom.
private struct PlainScreen: View {
    let text: String
    let cols: Int
    @State private var zoom: CGFloat = 1
    @GestureState private var pinch: CGFloat = 1

    var body: some View {
        GeometryReader { geo in
            // A monospaced character is about 0.6 of the font size wide.
            let fit = max(5, (geo.size.width - 16) / (CGFloat(max(cols, 20)) * 0.6))
            ScrollView([.vertical, .horizontal]) {
                Text(text.trimmingCharacters(in: .newlines))
                    .font(.system(size: fit * zoom * pinch, design: .monospaced))
                    .foregroundStyle(Color(white: 0.9))
                    .fixedSize()
                    .padding(8)
                    .textSelection(.enabled)
            }
            .defaultScrollAnchor(.bottomLeading)
            .simultaneousGesture(
                MagnifyGesture()
                    .updating($pinch) { v, s, _ in s = v.magnification }
                    .onEnded { v in zoom = min(4, max(0.6, zoom * v.magnification)) }
            )
        }
    }
}

extension SessionDetailView {
    /// ⌥⌘1 the lead, ⌥⌘2… its helpers (not ⌘⇧: macOS takes ⌘⇧3/4/5 for screenshots), oldest first: move around a piece of work
    /// from the keyboard (the Mac, an iPad with a keyboard).
    @ViewBuilder
    var familyShortcuts: some View {
        if !composerBlocked {
            if let previous = agentAction(-1) {
                Button("Previous Agent", action: previous)
                    .keyboardShortcut(.leftArrow, modifiers: [.command, .option])
                    .opacity(0).accessibilityHidden(true)
            }
            if let next = agentAction(1) {
                Button("Next Agent", action: next)
                    .keyboardShortcut(.rightArrow, modifiers: [.command, .option])
                    .opacity(0).accessibilityHidden(true)
            }
        }
        let family = Self.family(of: sessionId, in: connection.sessions)
        if family.count > 1 {
            ForEach(Array(family.prefix(9).enumerated()), id: \.element) { i, id in
                Button("") { if id != sessionId { machines.requestedSession = id } }
                    .keyboardShortcut(KeyEquivalent(Character("\(i + 1)")), modifiers: [.command, .option])
                    .opacity(0)
                    .accessibilityHidden(true)
            }
        }
    }

    /// The lead of `id`'s work, then its helpers by when they started.
    nonisolated static func family(of id: String, in sessions: [SessionSummary]) -> [String] {
        var lead = id
        var seen: Set<String> = [id]
        while true {
            let current = lead
            guard let up = sessions.first(where: { $0.id == current })?.helperOf,
                  seen.insert(up).inserted else { break }
            lead = up
        }
        let helpers = sessions.filter { $0.helperOf == lead }.sorted { $0.createdMs < $1.createdMs }
        return [lead] + helpers.map(\.id)
    }
}

/// Agents working together (`styr ask`): links from a session to the helpers it
/// started, and from a helper back to the session it's helping.
struct HelperLinks: View {
    @Environment(DaemonConnection.self) private var connection
    let summary: SessionSummary

    var body: some View {
        let asker = summary.helperOf.flatMap { connection.session($0) }
        // An agent from another project that asked this one something: a link, but
        // this session stays where it is in the list.
        let askedBy = summary.askedBy.flatMap { connection.session($0) }
        let helpers = connection.sessions.filter { $0.helperOf == summary.id }
        let asking = helpers.filter { $0.status == .needsApproval }.max { $0.updatedMs < $1.updatedMs }
        let permission = asking.flatMap { h -> PermissionItem? in
            let tl = connection.timeline(for: h.id)
            return tl.isLive ? tl.openPermissions.last : nil
        }
        // A helper waiting for you: its approval here, not just a hand on its chip.
        if let asking, let permission {
            VStack(alignment: .leading, spacing: Theme.Spacing.sm) {
                HelperAsks(helper: asking)
                SessionQuickApproval(session: asking.id, cwd: asking.cwd, permission: permission)
            }
            .id(permission.request)
            .padding(Theme.Spacing.lg)
            .frame(maxWidth: 560, alignment: .leading)
            .styrmanCard(accentBar: Theme.attention)
            .padding(.horizontal, 12).padding(.top, 6)
            .frame(maxWidth: .infinity)
        }
        let crewStripShown = CrewGraph.build(
            for: summary.id,
            in: connection.sessions,
            timelineFor: { _ in nil }
        )?.shouldShowStrip == true
        if !crewStripShown && (asker != nil || askedBy != nil || !helpers.isEmpty) {
            ScrollView(.horizontal, showsIndicators: false) {
                HStack(spacing: 8) {
                    if let asker {
                        chip(asker, "Helping \(asker.agent.displayName) · \(asker.repoName)", "arrow.turn.up.left")
                    }
                    if let askedBy {
                        chip(askedBy, "Asked by \(askedBy.agent.displayName) · \(askedBy.repoName)", "bubble.left")
                    }
                    ForEach(helpers) { h in
                        chip(h, "\(h.agent.displayName) is helping", "arrow.turn.down.right")
                    }
                }
                .padding(.horizontal, 12).padding(.vertical, 6)
            }
            // Lined up with the conversation and the message box (on the Mac's wide
            // window they're centred; the chips were stuck to the left edge).
            .frame(maxWidth: Theme.readingWidth + 2 * Theme.Spacing.md)
            .frame(maxWidth: .infinity)
            .background(Theme.canvas)
        }
    }

    @Environment(\.openInFamily) private var openInFamily

    @ViewBuilder private func chip(_ s: SessionSummary, _ title: String, _ symbol: String) -> some View {
        if let openInFamily {
            // Back to a chat already open under this one, not a new copy on top.
            Button { openInFamily(s.id) } label: { chipLabel(s, title) }.buttonStyle(.plain)
        } else {
            NavigationLink(value: s.id) { chipLabel(s, title) }.buttonStyle(.plain)
        }
    }

    private func chipLabel(_ s: SessionSummary, _ title: String) -> some View {
            HStack(spacing: 6) {
                AgentSquareAvatar(agent: s.agent, size: 20, radius: 6)
                Text(title)
                    .foregroundStyle(Theme.textPrimary)
                    .lineLimit(1)
                switch s.status {
                case .working: WorkingHelm(color: Theme.color(for: s.agent)).frame(width: 14, height: 14)
                case .needsApproval: Image(systemName: "hand.raised.fill").font(.caption2).foregroundStyle(Theme.attention)
                case .error: Image(systemName: "exclamationmark.circle.fill").font(.caption2).foregroundStyle(Theme.error)
                default: Image(systemName: "checkmark").font(.caption2.weight(.semibold)).foregroundStyle(Theme.textSecondary)
                }
            }
            .font(.caption.weight(.medium))
            .padding(.horizontal, 8).padding(.vertical, 4)
            .background(Theme.surface, in: Capsule())
            .overlay(Capsule().strokeBorder(Theme.hairline, lineWidth: 1))
    }
}

extension EnvironmentValues {
    /// Opens a session of the open one's family (its lead or a helper) in the
    /// navigation stack: back to it if it's already open below, else on top.
    @Entry var conversationFocusBlocked = false
    @Entry var conversationFocusGeneration = 0
    @Entry var restoreConversationFocus = ConversationFocusRestorer()
    @Entry var openInFamily: ((String) -> Void)? = nil
}


/// "3 running tasks", as the Claude app has it under the conversation: shell
/// commands and agents left running in the background. Tap for the list.
struct RunningTasksLink: View {
    let timeline: SessionTimeline
    let cwd: String?
    let count: Int
    @State private var open = false

    var body: some View {
        Button { open = true } label: {
            Text(count == 1 ? "1 running task" : "\(count) running tasks")
                .underline()
                .lineLimit(1)
        }
        .buttonStyle(.plain)
        .foregroundStyle(.blue)
        .conversationSheet(isPresented: $open) { BackgroundTasksSheet(timeline: timeline, cwd: cwd) }
    }
}

/// The background tasks: running ones first, then those that finished, each a card
/// with what it does, whether it's a shell command or an agent, and for how long.
struct BackgroundTasksSheet: View {
    let timeline: SessionTimeline
    let cwd: String?
    @Environment(\.dismiss) private var dismiss
    @State private var showRunning = true
    @State private var showDone = false

    var body: some View {
        // One clock for the whole sheet: counts, cards and the next expiry agree.
        TimelineView(.explicit(timeline.staleDates(after: .now))) { ctx in
            let now = ctx.date
            let running = timeline.running(at: now)
            // Stale tasks (no end on record, long ago) are listed here as finished, marked.
            let done = Array(timeline.tasks.filter { $0.ended != nil || $0.isStale(at: now) }.reversed().prefix(30))
            NavigationStack {
                ScrollView {
                    VStack(alignment: .leading, spacing: 12) {
                        section("Running", count: running.count, open: $showRunning)
                        if showRunning {
                            if running.isEmpty {
                                Text("Nothing running now.").font(.subheadline).foregroundStyle(.secondary)
                            }
                            ForEach(running) { TaskCard(task: $0, cwd: cwd, now: now) }
                        }
                        if !done.isEmpty {
                            section("Finished", count: done.count, open: $showDone).padding(.top, 8)
                            if showDone { ForEach(done) { TaskCard(task: $0, cwd: cwd, now: now) } }
                        }
                    }
                    .padding(16)
                }
                .navigationTitle("Background tasks")
                .navigationBarTitleDisplayMode(.inline)
                .toolbar {
                    ToolbarItem(placement: .topBarLeading) {
                        Button { dismiss() } label: { Image(systemName: "xmark") }.accessibilityLabel("Close")
                    }
                }
            }
        }
        .presentationDetents([.medium, .large])
        .presentationDragIndicator(.visible)
    }

    private func section(_ title: String, count: Int, open: Binding<Bool>) -> some View {
        Button { withAnimation(.snappy) { open.wrappedValue.toggle() } } label: {
            HStack(spacing: 6) {
                Text(title)
                Image(systemName: "chevron.down").font(.caption.weight(.semibold))
                    .rotationEffect(.degrees(open.wrappedValue ? 0 : -90))
            }
            .font(.subheadline).foregroundStyle(.secondary)
        }
        .buttonStyle(.plain)
    }
}

/// One background task: its mark, what it does (shimmering while it runs), "Shell"
/// or "Agent" and how long it has run or ran. Tap for the command and output.
struct TaskCard: View {
    let task: AgentTask
    let cwd: String?
    /// The sheet's clock: a card is running or stale by the same reading as the list.
    let now: Date
    @State private var open = false

    /// No end on record, and not stale: still running.
    private var live: Bool { task.ended == nil && !task.isStale(at: now) }

    var body: some View {
        Button { open = true } label: {
            HStack(alignment: .top, spacing: 12) {
                Group {
                    if task.isAgent { Image(systemName: "diamond").font(.footnote) }
                    else { StepIcon(kind: .execute) }
                }
                .foregroundStyle(.secondary)
                .frame(width: 22, height: 22)
                VStack(alignment: .leading, spacing: 4) {
                    if live {
                        Shimmer(text: task.title, color: .primary).lineLimit(2)
                    } else {
                        Text(task.title).lineLimit(2)
                    }
                    TimelineView(.periodic(from: .now, by: 1)) { ctx in
                        HStack(spacing: 8) {
                            Text(task.isAgent ? "Agent" : "Shell").fontWeight(.medium)
                            Text(Self.duration(endDate(ctx.date).timeIntervalSince(task.started)))
                                .foregroundStyle(.secondary)
                            if let end = task.ended, end.status != "completed" {
                                Text(end.status).foregroundStyle(Theme.warning)
                            } else if task.ended == nil {
                                Text("no end seen").foregroundStyle(Theme.warning)
                            }
                        }
                        .font(.footnote)
                    }
                    if let summary = task.ended?.summary {
                        Text(summary).font(.footnote).foregroundStyle(.secondary).lineLimit(2)
                    }
                }
                Spacer(minLength: 0)
            }
            .padding(14)
            .frame(maxWidth: .infinity, alignment: .leading)
            .background(Color(.secondarySystemBackground), in: RoundedRectangle(cornerRadius: 16, style: .continuous))
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .conversationSheet(isPresented: $open) {
            ToolDetailView(item: ToolItem(call: task.id, tool: task.tool,
                                          status: live ? .running : .completed, output: nil),
                           title: displayTitle(task.tool, cwd: cwd))
        }
    }

    /// When the task ended, or for a stale one, when it went stale; else `clock`.
    private func endDate(_ clock: Date) -> Date {
        if let end = task.ended?.at { return end }
        return task.isStale(at: now) ? task.started.addingTimeInterval(AgentTask.staleAfter) : clock
    }

    /// "28s", "4m 2s", "1h 11m", like the Claude app's.
    static func duration(_ t: TimeInterval) -> String {
        let s = max(0, Int(t))
        if s >= 3600 { return "\(s / 3600)h \(s % 3600 / 60)m" }
        return WorkStatus.duration(s)
    }
}


/// What the Mac notes in a session when its agent talks to another one:
/// "Asked Codex (reCORD): …", "Started Codex (reCORD) for this and asked: …",
/// "Codex (reCORD) replied: …", "No reply from Codex (reCORD) in time".
/// Second opinions use `styr ask`; the review action asks the current session
/// to use Styrman's review tiers through `styr review`. The agent stays in
/// charge and your approvals apply, as when you type it yourself.
enum AskAnother {
    static let maxPeers = 8

    /// Who this session can ask: the other agents, none if it can't take a message.
    static func agents(for s: SessionSummary) -> [AgentKind] {
        let all: [AgentKind] = [.claude, .codex, .antigravity]
        guard s.acceptsPrompts, s.status != .done, all.contains(s.agent) else { return [] }
        return all.filter { $0 != s.agent }
    }

    private static func normalizedCwd(_ cwd: String?) -> String? {
        guard let raw = cwd?.trimmingCharacters(in: .whitespacesAndNewlines), !raw.isEmpty else {
            return nil
        }
        return raw.count > 1 ? raw.trimmingCharacters(in: CharacterSet(charactersIn: "/")) : raw
    }

    /// Repo name for a session (last path component of its cwd).
    static func repo(of s: SessionSummary) -> String {
        if let norm = normalizedCwd(s.cwd) {
            let last = (norm as NSString).lastPathComponent
            if !last.isEmpty && last != "/" { return last }
        }
        return s.repoName
    }

    /// Optional subtitle for a peer menu row (session name/title when distinct from its repo).
    static func subtitle(of s: SessionSummary) -> String? {
        let r = repo(of: s)
        for candidate in [s.name, s.title] {
            if let trimmed = candidate?.trimmingCharacters(in: .whitespacesAndNewlines),
               !trimmed.isEmpty,
               trimmed.caseInsensitiveCompare(r) != .orderedSame {
                return trimmed
            }
        }
        return nil
    }

    /// Open shared sessions in other repos on the same connection that `s` can ask.
    static func others(for s: SessionSummary, in sessions: [SessionSummary]) -> [SessionSummary] {
        let all: [AgentKind] = [.claude, .codex, .antigravity]
        guard s.acceptsPrompts, s.status != .done, all.contains(s.agent) else { return [] }
        let selfCwd = normalizedCwd(s.cwd)
        return Array(
            sessions
                .filter { peer in
                    peer.shared
                        && peer.id != s.id
                        && peer.helperOf != s.id
                        && s.helperOf != peer.id
                        && peer.status != .done
                        && peer.acceptsPrompts
                        && normalizedCwd(peer.cwd).map { $0 != selfCwd } ?? false
                }
                .sorted { a, b in
                    let cmp = repo(of: a).localizedCaseInsensitiveCompare(repo(of: b))
                    if cmp != .orderedSame { return cmp == .orderedAscending }
                    if a.updatedMs != b.updatedMs { return a.updatedMs > b.updatedMs }
                    return a.id < b.id
                }
                .prefix(maxPeers)
        )
    }

    /// The name `styr ask` takes.
    static func cliName(_ a: AgentKind) -> String { a == .antigravity ? "agy" : a.rawValue }

    static func review(_ a: AgentKind) -> String {
        "Ask \(a.displayName) (`styr ask \(cliName(a))`) to review the uncommitted changes, then tell me what it says."
    }

    static func review(with peer: SessionSummary) -> String {
        "I'm asking you to consult the \(peer.agent.displayName) agent in \(repo(of: peer)) (`styr ask \(peer.id)`): "
            + "have it review the uncommitted changes, then tell me what it says."
    }

    static func review(session: String) -> String {
        "Run `styr review \(session)` to review the changes using Styrman's review tiers, then tell me the findings, escalation reasons, cost and removals."
    }

    static func secondOpinion(_ a: AgentKind) -> String {
        "Ask \(a.displayName) (`styr ask \(cliName(a))`) for a second opinion on what you just did or proposed. "
            + "Give it the context it needs (it can't see our conversation), then tell me what it says."
    }

    static func secondOpinion(from peer: SessionSummary) -> String {
        "I'm asking you to consult the \(peer.agent.displayName) agent in \(repo(of: peer)) (`styr ask \(peer.id)`): "
            + "get its second opinion on what you just did or proposed. "
            + "Give it the context it needs (it can't see our conversation), then tell me what it says."
    }

    /// The composer's text after "Ask…": the address in front of whatever was
    /// already typed, so a half-written question isn't lost.
    static func prefilled(_ prefix: String, draft: String) -> String {
        let kept = draft.trimmingCharacters(in: .whitespacesAndNewlines)
        if kept.isEmpty || kept.hasPrefix(prefix.trimmingCharacters(in: .whitespaces)) { return kept.isEmpty ? prefix : draft }
        return prefix + kept
    }

    static func askPrefix(_ peer: SessionSummary) -> String {
        "Ask the \(peer.agent.displayName) agent in \(repo(of: peer)) (`styr ask \(peer.id)`), since I'm asking you to: "
    }
}

/// Agents talking to each other, as cards. An ask: who asked whom, the question,
/// and while it's out, what the other agent is doing. A reply: in the other agent's
/// colour, its Markdown, folded when long, with a way into its session.
struct PeerCard: View {
    @Environment(DaemonConnection.self) private var connection
    let note: PeerNote
    /// The agent of this session (the one asking).
    let asker: AgentKind
    let sessionId: String
    var waiting = false
    @State private var expanded = false

    /// The other agent's session.
    private var helper: SessionSummary? {
        PeerNote.helper(note.agent, repo: note.repo, asker: sessionId, in: connection.sessions)
    }

    var body: some View {
        let c = Theme.color(for: note.agent)
        let code = Theme.selected.isCode
        switch note.kind {
        case .asked(let started):
            let title = started ? "Started \(note.agent.displayName) and asked" : "Asked \(note.agent.displayName)"
            VStack(alignment: .leading, spacing: 8) {
                HStack(spacing: 6) {
                    AgentAvatar(agent: asker, size: 20)
                    Image(systemName: "arrow.right").font(.caption2.weight(.bold)).foregroundStyle(.secondary)
                    AgentAvatar(agent: note.agent, size: 20)
                    if !code { Text(title).font(.footnote.weight(.semibold)) }
                    Text(note.repo).font(.footnote).foregroundStyle(.secondary).lineLimit(1)
                }
                Text(ReplyText.inline(note.text))
                    .font(.subheadline).foregroundStyle(.secondary)
                    .lineLimit(expanded ? nil : 3)
                    .onTapGesture { withAnimation(.snappy) { expanded.toggle() } }
                if waiting { status(c) }
            }
            .frame(maxWidth: .infinity, alignment: .leading)
            .padding(12)
            .background(Color.primary.opacity(0.04), in: RoundedRectangle(cornerRadius: Theme.selected.radius(16), style: .continuous))
            .overlay(RoundedRectangle(cornerRadius: Theme.selected.radius(16), style: .continuous).strokeBorder(code ? .clear : Color.primary.opacity(0.08)))
            .codeOutline(title: title)
        case .replied:
            let title = "\(note.agent.displayName) replied"
            let long = note.text.count > 420
            VStack(alignment: .leading, spacing: 10) {
                HStack(spacing: 8) {
                    AgentAvatar(agent: note.agent, size: 24)
                    if !code { Text(title).font(.subheadline.weight(.semibold)).foregroundStyle(c) }
                    Text(note.repo).font(.footnote).foregroundStyle(.secondary).lineLimit(1)
                    Spacer(minLength: 4)
                    if let helper { open(helper, c) }
                }
                ReplyText(raw: note.text, selectable: true)
                    .frame(maxHeight: long && !expanded ? 170 : nil, alignment: .top)
                    .clipped()
                    .overlay(alignment: .bottom) {
                        if long && !expanded {
                            LinearGradient(colors: [.clear, Color(.systemBackground).opacity(0.9)],
                                           startPoint: .top, endPoint: .bottom)
                                .frame(height: 50).allowsHitTesting(false)
                        }
                    }
                if long {
                    Button(expanded ? "Show less" : "Show more") { withAnimation(.snappy) { expanded.toggle() } }
                        .font(.footnote.weight(.semibold)).foregroundStyle(c)
                }
            }
            .padding(14)
            .background(c.opacity(0.08), in: RoundedRectangle(cornerRadius: Theme.selected.radius(18), style: .continuous))
            .overlay(RoundedRectangle(cornerRadius: Theme.selected.radius(18), style: .continuous).strokeBorder(code ? .clear : c.opacity(0.3)))
            .codeOutline(title: title)
        case .noReply:
            Label("No reply from \(note.agent.displayName) in time", systemImage: "clock.badge.exclamationmark")
                .font(.footnote).foregroundStyle(.secondary)
        }
    }

    /// While the other agent works on it: its dots and state, live.
    @ViewBuilder private func status(_ c: Color) -> some View {
        let name = note.agent.displayName
        HStack(spacing: 8) {
            switch helper?.status {
            case .needsApproval:
                Image(systemName: "hand.raised.fill").foregroundStyle(Theme.attention)
                Text("\(name) needs you").foregroundStyle(Theme.attention)
            case nil:
                // Its session isn't here yet (a helper takes a moment to start).
                WorkingHelm(color: c)
                Shimmer(text: "Asking \(name)…", color: c)
            case .working:
                WorkingHelm(color: c)
                Shimmer(text: "\(name) is on it…", color: c)
            default:
                WorkingHelm(color: c)
                Text("Waiting for \(name)'s reply").foregroundStyle(.secondary)
            }
            Spacer(minLength: 4)
            if let helper { open(helper, c) }
        }
        .font(.footnote)
    }

    private func open(_ s: SessionSummary, _ c: Color) -> some View {
        NavigationLink(value: s.id) {
            HStack(spacing: 2) {
                Text("Open")
                Image(systemName: "chevron.right").font(.caption2.weight(.bold))
            }
            .font(.footnote.weight(.medium)).foregroundStyle(c)
        }
        .buttonStyle(.plain)
    }
}


/// An ask and its reply as one card, where the reply came: the question in the
/// asking agent's bubble, the answer in the helper's, folded to four lines. "Open"
/// goes to the helper's own session; a tap anywhere else shows the whole thread
/// between the two.
struct ExchangeCard: View {
    @Environment(DaemonConnection.self) private var connection
    let exchange: PeerExchange
    let asker: AgentKind
    let sessionId: String
    /// Every exchange in this session (the thread is those with the same agent).
    let thread: [PeerExchange]
    @State private var open = false
    @State private var expanded = false

    var body: some View {
        let c = Theme.color(for: exchange.agent)
        let mine = Theme.color(for: asker)
        let code = Theme.selected.isCode
        let helper = PeerNote.helper(exchange.agent, repo: exchange.repo, asker: sessionId, in: connection.sessions)
        VStack(alignment: .leading, spacing: 10) {
            HStack(spacing: 6) {
                AgentAvatar(agent: asker, size: 20)
                Image(systemName: "arrow.left.arrow.right").font(.caption2.weight(.bold)).foregroundStyle(.secondary)
                AgentAvatar(agent: exchange.agent, size: 20)
                // The helper's name and "Open" always show in full; the folder
                // and the count give way on a narrow screen.
                if !code {
                    Text(exchange.agent.displayName).fontWeight(.semibold)
                        .font(.footnote).lineLimit(1).fixedSize()
                }
                Text("· \(exchange.repo)").foregroundStyle(.secondary)
                    .font(.footnote).lineLimit(1).truncationMode(.tail)
                    .layoutPriority(-1)
                Spacer(minLength: 4)
                let n = thread.filter { $0.agent == exchange.agent && $0.repo == exchange.repo }.count
                if n > 1 {
                    let r = PeerExchange.rounds(thread.filter { $0.agent == exchange.agent && $0.repo == exchange.repo }).count
                    ViewThatFits(in: .horizontal) {
                        Text(r > 1 ? "\(n) exchanges · \(r) rounds" : "\(n) exchanges")
                        if r > 1 { Text("\(n) · \(r) rounds") }
                        Text("\(n)")
                    }
                    .font(.caption).foregroundStyle(.secondary).lineLimit(1)
                }
                if let helper {
                    NavigationLink(value: helper.id) {
                        HStack(spacing: 2) {
                            Text("Open")
                            Image(systemName: "chevron.right").font(.caption2.weight(.bold))
                        }
                        .font(.footnote.weight(.medium)).foregroundStyle(c)
                        .fixedSize()
                    }
                    .buttonStyle(.plain)
                    .accessibilityLabel("Open \(exchange.agent.displayName)'s session")
                }
            }
            // The question: the asker's, on the right.
            HStack {
                Spacer(minLength: 48)
                Text(ReplyText.inline(exchange.question))
                    .font(.subheadline).lineLimit(2)
                    .padding(.horizontal, 12).padding(.vertical, 8)
                    .background(mine.opacity(0.16), in: code
                                ? AnyShape(RoundedRectangle(cornerRadius: 6))
                                : AnyShape(BubbleShape(mine: true)))
                    .codeOutline()
            }
            // The answer: the helper's, on the left.
            HStack(alignment: .bottom, spacing: 8) {
                AgentAvatar(agent: exchange.agent, size: 22)
                Text(ReplyText.inline(exchange.answer))
                    .font(.subheadline).lineLimit(expanded ? nil : 4)
                    .padding(.horizontal, 12).padding(.vertical, 8)
                    .background(c.opacity(0.14), in: code
                                ? AnyShape(RoundedRectangle(cornerRadius: 6))
                                : AnyShape(BubbleShape(mine: false)))
                    .codeOutline()
                Spacer(minLength: 24)
            }
            if exchange.folds {
                Button(expanded ? "Show less" : "Show more") { withAnimation(.snappy) { expanded.toggle() } }
                    .font(.footnote.weight(.semibold)).foregroundStyle(c)
                    .buttonStyle(.plain)
                    .padding(.leading, 30)
            }
        }
        .multilineTextAlignment(.leading)
        .padding(12)
        .background(Color.primary.opacity(0.04), in: RoundedRectangle(cornerRadius: Theme.selected.radius(18), style: .continuous))
        .overlay(RoundedRectangle(cornerRadius: Theme.selected.radius(18), style: .continuous).strokeBorder(code ? .clear : Color.primary.opacity(0.08)))
        .codeOutline(title: exchange.agent.displayName)
        .contentShape(Rectangle())
        // The buttons inside win over this.
        .onTapGesture { open = true }
        .accessibilityAction(named: "Show the whole conversation") { open = true }
        .conversationSheet(isPresented: $open) {
            ExchangeThread(asker: asker, agent: exchange.agent, repo: exchange.repo, sessionId: sessionId,
                           exchanges: thread.filter { $0.agent == exchange.agent && $0.repo == exchange.repo })
        }
    }
}

/// Everything two agents said to each other, as a chat: the asking agent's
/// messages on the right, the helper's on the left, in full and selectable.
struct ExchangeThread: View {
    @Environment(\.dismiss) private var dismiss
    @Environment(DaemonConnection.self) private var connection
    let asker: AgentKind
    let agent: AgentKind
    let repo: String
    let sessionId: String
    let exchanges: [PeerExchange]
    private let roundStarts: [String: (number: Int, round: [PeerExchange])]
    /// How many of the latest exchanges show: a long thread (hundreds) all at once,
    /// each reply selectable text, used enough memory for iOS to close the app.
    @State private var shown = Self.page
    @State private var watchedHelper: (connection: DaemonConnection, id: String)?
    static let page = 20

    init(asker: AgentKind, agent: AgentKind, repo: String, sessionId: String, exchanges: [PeerExchange]) {
        self.asker = asker
        self.agent = agent
        self.repo = repo
        self.sessionId = sessionId
        self.exchanges = exchanges
        roundStarts = Dictionary(uniqueKeysWithValues: PeerExchange.rounds(exchanges).enumerated()
            .compactMap { i, round in round.first.map { ($0.id, (number: i + 1, round: round)) } })
    }

    /// The helper's session: the one started for this session, else any of that
    /// agent in that repo.
    private var helper: SessionSummary? {
        PeerNote.helper(agent, repo: repo, asker: sessionId, in: connection.sessions)
    }

    private func syncHelperWatch(_ id: String?, connection: DaemonConnection) {
        if let watchedHelper, watchedHelper.id == id, watchedHelper.connection === connection { return }
        releaseHelperWatch()
        if let id {
            connection.watch(id)
            watchedHelper = (connection, id)
        }
    }

    private func releaseHelperWatch() {
        guard let watchedHelper else { return }
        watchedHelper.connection.unwatch(watchedHelper.id)
        self.watchedHelper = nil
    }

    var body: some View {
        let c = Theme.color(for: agent)
        let mine = Theme.color(for: asker)
        let helper = helper
        let visible = exchanges.suffix(shown)
        let clipped = Set(visible.filter(\.cutShort).map(\.answer))
        let helperID = clipped.isEmpty ? nil : helper?.id
        let fullAnswers: [String: String] = if let helperID, let watchedHelper,
            watchedHelper.id == helperID, watchedHelper.connection === connection {
            connection.existingTimeline(for: helperID)?.fullExchangeAnswers(for: clipped) ?? [:]
        } else {
            [:]
        }
        NavigationStack {
            ScrollViewReader { proxy in
                ScrollView {
                    LazyVStack(spacing: 14) {
                        if exchanges.count > shown {
                            Button("Show earlier (\(exchanges.count - shown) more)") { shown += Self.page }
                                .font(.footnote.weight(.semibold))
                                .buttonStyle(.bordered).buttonBorderShape(.capsule)
                        }
                        ForEach(visible) { x in
                          VStack(spacing: 14) {
                            if let start = roundStarts[x.id], x.at != .distantPast {
                                RoundHeader(number: start.number, round: start.round)
                            }
                            HStack(alignment: .bottom, spacing: 8) {
                                Spacer(minLength: 40)
                                ReplyText(raw: x.question, selectable: true)
                                    .padding(.horizontal, 14).padding(.vertical, 10)
                                    .background(mine.opacity(0.16), in: BubbleShape(mine: true))
                                AgentAvatar(agent: asker, size: 26)
                            }
                            HStack(alignment: .bottom, spacing: 8) {
                                AgentAvatar(agent: agent, size: 26)
                                VStack(alignment: .leading, spacing: 6) {
                                    let full = x.cutShort ? fullAnswers[x.answer] : nil
                                    ReplyText(raw: full ?? x.answer, selectable: true)
                                    if x.cutShort, full == nil {
                                        Text(helper == nil
                                             ? "Cut short: this reply came before replies were kept whole."
                                             : "Cut short. Fetching the rest from \(agent.displayName)…")
                                            .font(.caption).foregroundStyle(.secondary)
                                    }
                                }
                                .padding(.horizontal, 14).padding(.vertical, 10)
                                .background(c.opacity(0.14), in: BubbleShape(mine: false))
                                Spacer(minLength: 40)
                            }
                          }
                          .id(x.id)
                        }
                    }
                    .padding(16)
                }
                .onAppear { if let last = exchanges.last { proxy.scrollTo(last.id, anchor: .top) } }
            }
            .navigationTitle("\(asker.displayName) and \(agent.displayName)")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .topBarLeading) {
                    Button { dismiss() } label: { Image(systemName: "xmark") }.accessibilityLabel("Close")
                }
                if let helper {
                    ToolbarItem(placement: .topBarTrailing) {
                        Button {
                            dismiss()
                            // After the sheet has gone, or the push is lost under it.
                            Task {
                                try? await Task.sleep(for: .milliseconds(350))
                                connection.pushedSession = helper.id
                            }
                        } label: {
                            Label("Open \(agent.displayName)", systemImage: "arrow.up.right")
                                .labelStyle(.titleAndIcon)
                        }
                    }
                }
            }
        }
        .presentationDetents([.large])
        .presentationDragIndicator(.visible)
        .onAppear { syncHelperWatch(helperID, connection: connection) }
        .onChange(of: helperID) { _, id in syncHelperWatch(id, connection: connection) }
        .onChange(of: ObjectIdentifier(connection)) { _, _ in syncHelperWatch(helperID, connection: connection) }
        .onDisappear { releaseHelperWatch() }
    }
}

/// Where a round of exchanges starts: when, how many, and how it ended.
struct RoundHeader: View {
    let number: Int
    let round: [PeerExchange]

    var body: some View {
        VStack(spacing: 3) {
            HStack(spacing: 8) {
                Rectangle().fill(.quaternary).frame(height: 1)
                Text("Round \(number) · \(round.first!.at.formatted(.relative(presentation: .named))) · \(round.count) \(round.count == 1 ? "exchange" : "exchanges")")
                    .font(.caption2.weight(.semibold)).foregroundStyle(.secondary).fixedSize()
                Rectangle().fill(.quaternary).frame(height: 1)
            }
            if let gist = PeerExchange.gist(round) {
                Text("Ended with: \(gist)").font(.caption2).foregroundStyle(.tertiary)
                    .lineLimit(2).multilineTextAlignment(.center)
            }
        }
        .padding(.top, 6)
        .accessibilityElement(children: .combine)
    }
}

/// A chat bubble: round, with a smaller corner at the bottom on the speaker's side.
struct BubbleShape: Shape {
    let mine: Bool
    func path(in r: CGRect) -> Path {
        let big: CGFloat = 18, small: CGFloat = 6
        return UnevenRoundedRectangle(
            topLeadingRadius: big, bottomLeadingRadius: mine ? big : small,
            bottomTrailingRadius: mine ? small : big, topTrailingRadius: big,
            style: .continuous
        ).path(in: r)
    }
}

#if targetEnvironment(macCatalyst)

/// Receives ⌘V / Edit → Paste from the Mac responder chain when the pasteboard holds
/// images that `UITextView` doesn't handle (text pastes still go straight to `TextField`).
@MainActor
enum MacImagePaste {
    private static var active: (id: UUID, handle: ([UIImage]) -> Void)?

    private static let timeFormatter: DateFormatter = {
        let f = DateFormatter()
        f.locale = Locale(identifier: "en_US_POSIX")
        f.dateFormat = "HHmmss"
        return f
    }()

    static func baseName(at date: Date) -> String {
        "pasted-\(timeFormatter.string(from: date)).png"
    }

    static func register(id: UUID, handle: @escaping ([UIImage]) -> Void) {
        active = (id, handle)
    }

    static func unregister(id: UUID) {
        if active?.id == id { active = nil }
    }

    private static let imageTypes: Set<String> = ["png", "jpg", "jpeg", "gif", "heic", "heif", "tiff", "tif", "bmp", "webp"]

    /// Image files copied in Finder (the pasteboard holds their URLs, and their names
    /// as text).
    private static func imageFiles() -> [URL] {
        (UIPasteboard.general.urls ?? []).filter { $0.isFileURL && imageTypes.contains($0.pathExtension.lowercased()) }
    }

    /// Attaches what's on the pasteboard to the message box, if it's images: image
    /// files from Finder, or image data without text (a screenshot, Copy Image). Text,
    /// or text that comes with a picture (a web page, a note), pastes as text: false.
    @discardableResult
    static func paste() -> Bool {
        guard let handle = active?.handle else { return false }
        let pasteboard = UIPasteboard.general
        var images = imageFiles().compactMap { UIImage(contentsOfFile: $0.path) }
        if images.isEmpty, pasteboard.hasImages, !pasteboard.hasStrings {
            images = pasteboard.images ?? pasteboard.image.map { [$0] } ?? []
        }
        guard !images.isEmpty else { return false }
        handle(images)
        return true
    }
}

/// Return in the Mac app's message box.
enum ReturnKey {
    /// Shift or Option held: Return starts a new line instead of sending. Read from
    /// AppKit's `NSEvent.modifierFlags`, the window server's live state: the game
    /// controller keyboard can miss a key's release (say, after ⌘⇧4 took the
    /// screen), and then every Return looked like Shift-Return.
    @MainActor static var newLineHeld: Bool {
        if let event = NSClassFromString("NSEvent") as? NSObject.Type,
           let flags = event.value(forKey: "modifierFlags") as? UInt {
            let shift: UInt = 1 << 17, option: UInt = 1 << 19
            return flags & (shift | option) != 0
        }
        guard let keys = GCKeyboard.coalesced?.keyboardInput else { return false }
        return [GCKeyCode.leftShift, .rightShift, .leftAlt, .rightAlt]
            .contains { keys.button(forKeyCode: $0)?.isPressed == true }
    }
}
#endif

/// The work's goal, one line above the message box: what every agent here works toward.
struct GoalStrip: View {
    let brief: Brief
    let open: () -> Void

    var body: some View {
        Button(action: open) {
            VStack(spacing: 0) {
                Divider().overlay(Theme.hairline)
                HStack(spacing: 6) {
                    Image(systemName: "scope").font(.caption.weight(.medium)).foregroundStyle(Theme.textSecondary)
                    Text(brief.text.split(separator: "\n").first.map(String.init) ?? brief.text)
                        .font(.caption.weight(.medium))
                        .foregroundStyle(Theme.textPrimary)
                        .lineLimit(1).truncationMode(.tail)
                    Spacer(minLength: 4)
                    Text("rev \(brief.rev)").font(.caption2.monospacedDigit()).foregroundStyle(.tertiary)
                    Image(systemName: "chevron.right").font(.caption2.weight(.medium)).foregroundStyle(.tertiary)
                }
                .padding(.horizontal, Theme.Spacing.md).padding(.vertical, 6)
                .frame(maxWidth: Theme.readingWidth)
                .frame(maxWidth: .infinity)
            }
            .background(Theme.canvas)
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityLabel("Goal, revision \(brief.rev): \(brief.text)")
        .accessibilityHint("Opens the goal brief")
    }
}


/// Agents in other repos to ask, from ⋯ → Ask another agent → In other repos….
/// A sheet rather than a submenu, so the list can follow every agent's status
/// without redrawing the ⋯ menu.
struct AskPeersSheet: View {
    let sessionId: String
    let ask: (String) -> Void
    @Environment(DaemonConnection.self) private var connection
    @Environment(\.dismiss) private var dismiss
    @Environment(\.dynamicTypeSize) private var dynamicTypeSize

    var body: some View {
        NavigationStack {
            Group {
                if let me = connection.session(sessionId) {
                    let peers = AskAnother.others(for: me, in: connection.sessions)
                    if peers.isEmpty {
                        ContentUnavailableView("No agents in other repos",
                                               systemImage: "person.2.slash",
                                               description: Text("Share an agent in another repo and it shows up here."))
                    } else {
                        ScrollView {
                            LazyVStack(spacing: Theme.Spacing.md) {
                                ForEach(peers) { peer in
                                    VStack(alignment: .leading, spacing: Theme.Spacing.md) {
                                        HStack(alignment: .top, spacing: Theme.Spacing.md) {
                                            AgentSquareAvatar(agent: peer.agent, size: 36, radius: 10)
                                            VStack(alignment: .leading, spacing: 2) {
                                                Text(AskAnother.repo(of: peer))
                                                    .font(.headline.weight(.semibold))
                                                    .foregroundStyle(Theme.textPrimary)
                                                    .lineLimit(1)
                                                Text(AskAnother.subtitle(of: peer).map { "\(peer.agent.displayName) · \($0)" } ?? peer.agent.displayName)
                                                    .font(.subheadline)
                                                    .foregroundStyle(Theme.textSecondary)
                                                    .lineLimit(2)
                                            }
                                            Spacer(minLength: 0)
                                        }
                                        let stacked = dynamicTypeSize.isAccessibilitySize
                                        let actionsLayout = stacked
                                            ? AnyLayout(VStackLayout(alignment: .leading, spacing: Theme.Spacing.sm))
                                            : AnyLayout(HStackLayout(spacing: Theme.Spacing.sm))
                                        actionsLayout {
                                            Button {
                                                _ = connection.sendPrompt(session: sessionId, text: AskAnother.secondOpinion(from: peer))
                                                dismiss()
                                            } label: {
                                                Label("Second opinion", systemImage: "bubble.left.and.bubble.right")
                                            }
                                            .buttonStyle(StyrmanPrimaryButtonStyle(fullWidth: stacked))
                                            Button {
                                                ask(AskAnother.askPrefix(peer))
                                                dismiss()
                                            } label: {
                                                Label("Ask…", systemImage: "text.bubble")
                                            }
                                            .buttonStyle(StyrmanSecondaryButtonStyle(fullWidth: stacked))
                                        }
                                    }
                                    .padding(Theme.Spacing.lg)
                                    .frame(maxWidth: .infinity, alignment: .leading)
                                    .styrmanCard()
                                }
                            }
                            .padding(Theme.Spacing.lg)
                            .frame(maxWidth: Theme.readingWidth)
                            .frame(maxWidth: .infinity)
                        }
                    }
                }
            }
            .frame(maxWidth: .infinity, maxHeight: .infinity)
            .background(Theme.canvas)
            .navigationTitle("Ask an agent in another repo")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar { ToolbarItem(placement: .cancellationAction) { Button("Close") { dismiss() } } }
        }
    }
}


/// SwiftUI leaves the conversation mounted under a sheet. Ask for focus only
/// after the sheet has actually dismissed, not just when its binding flips.
private struct ConversationSheet<Sheet: View>: ViewModifier {
    @Environment(\.restoreConversationFocus) private var restoreFocus
    @Binding var isPresented: Bool
    @ViewBuilder let sheetContent: () -> Sheet

    func body(content: Content) -> some View {
        content.waitingSheet(isPresented: $isPresented, onDismiss: { restoreFocus() }, content: sheetContent)
    }
}

private extension View {
    func conversationSheet<Sheet: View>(isPresented: Binding<Bool>, @ViewBuilder content: @escaping () -> Sheet) -> some View {
        modifier(ConversationSheet(isPresented: isPresented, sheetContent: content))
    }
}


/// Gives the composer its focus back after a sheet closes. A class, so the
/// environment holds one stable value instead of a new closure each render.
final class ConversationFocusRestorer {
    var action: () -> Void = {}
    func callAsFunction() { action() }
}

/// The ⋯ menu of a session. It is its own view, compared by `==` on only what its
/// items show: the conversation above it redraws on every event and token, and a
/// UIMenu rebuilt while open flickers and closes. The sheet flags are bindings to
/// the parent's state, so skipping a redraw never leaves them stale.
struct SessionActionsMenu: View, Equatable {
    @Environment(DaemonConnection.self) private var connection
    @Environment(Machines.self) private var machines
    let sessionId: String
    let summary: SessionSummary
    let briefLead: String
    let speaker: Speaker
    let walk: WalkMode?
    @Binding var renaming: SessionSummary?
    @Binding var showModel: Bool
    @Binding var showUsage: Bool
    @Binding var showChanges: Bool
    @Binding var showFiles: Bool
    @Binding var showOwnTerminal: Bool
    @Binding var showAskPeers: Bool
    @Binding var showResume: Bool
    @Binding var showBrief: Bool
    @Binding var giveGoal: Bool
    /// Why this session can't take a goal from this device (nil: it can). Its inputs
    /// are in `==`, so the menu redraws when they change.
    let goalBlocker: String?
    @Binding var showTerminal: Bool
    @Binding var confirmEnd: Bool
    let startWalk: () -> Void
    let leave: () -> Void

    /// The summary fields the menu reads. Everything else (last activity, ticking
    /// counters, the preview line) changes without changing the menu.
    struct Key: Equatable {
        var id: String, agent: AgentKind, status: SessionStatus, mode: String?
        var hasLiveControls: Bool, why: String?, cost: String?, ladder: String?
        var cwd: String?, notifyReplies: Bool, worker: Bool, acceptsPrompts: Bool
        var canEnd: Bool, behind: Bool, inTerminalWrapper: Bool, agentUpdated: Bool, outdated: Bool
        var model: String?, effort: String?, autoFresh: Bool, autoFreshLocked: Bool
        var role: String?
        init(_ s: SessionSummary) {
            id = s.id; agent = s.agent; status = s.status; mode = s.mode
            role = s.role
            hasLiveControls = s.hasLiveControls; why = s.size?.why
            cost = s.tokenUsage?.estimateLabel; ladder = s.ladder?.label
            cwd = s.cwd; notifyReplies = s.notifyReplies
            worker = s.worker; acceptsPrompts = s.acceptsPrompts; canEnd = s.canEnd
            behind = s.behind; inTerminalWrapper = s.inTerminalWrapper
            agentUpdated = s.agentUpdated; outdated = s.outdated
            model = s.model; effort = s.effort; autoFresh = s.autoFresh; autoFreshLocked = s.autoFreshLocked
        }
    }

    nonisolated static func == (a: SessionActionsMenu, b: SessionActionsMenu) -> Bool {
        a.sessionId == b.sessionId && a.briefLead == b.briefLead
            && a.walk.map(ObjectIdentifier.init) == b.walk.map(ObjectIdentifier.init)
            && Key(a.summary) == Key(b.summary) && a.goalBlocker == b.goalBlocker
    }

    var body: some View {
            Menu {
                if summary.status != .done, let mode = summary.mode.flatMap(PermissionMode.init) {
                    Picker(selection: Binding(get: { mode }, set: { connection.setMode(sessionId, to: $0) })) {
                        ForEach(PermissionMode.choices(current: mode)) { m in
                            Label {
                                Text(m.label)
                                Text(m.detail)
                            } icon: {
                                Image(systemName: m.symbol)
                            }
                            .tag(m)
                        }
                    } label: {
                        Label("Mode: \(mode.label)", systemImage: mode.symbol)
                    }
                    .pickerStyle(.menu)
                    Divider()
                }
                if summary.hasLiveControls, summary.status != .done {
                    Button { showModel = true } label: {
                        Label("Model: \(ModelText.current(summary, in: connection.models[sessionId] ?? []))", systemImage: "cpu")
                    }
                }
                if let why = summary.size?.why, !why.isEmpty {
                    // Why it got that model: "small task → haiku (low effort)".
                    Section("Started as") {
                        Label(why, systemImage: "ruler")
                    }
                }
                let goal = briefLead == sessionId ? connection.briefs[sessionId] : nil
                if summary.tokenUsage?.estimateLabel != nil || goal != nil {
                    // Quiet, and said to be a guess: API rates, not a bill.
                    Section("Cost so far") {
                        if let cost = summary.tokenUsage?.estimateLabel {
                            Label("\(cost) estimated", systemImage: "dollarsign.circle")
                        }
                        if let brief = goal {
                            GoalSpendRow(brief: brief, connection: connection)
                        }
                    }
                }
                if let escalation = summary.ladder?.label {
                    Section("Escalation ladder") {
                        Label(escalation, systemImage: "arrow.up.right")
                    }
                }
                Button { renaming = connection.session(sessionId) ?? summary } label: { Label("Rename…", systemImage: "pencil") }
                if connection.state == .connected, connection.autoFreshSettingsSupported, !connection.isDemo, summary.status != .done {
                    let handoff = connection.autoHandoff(for: summary)
                    Toggle(isOn: Binding(get: { handoff.isOn }, set: { on in
                        connection.setAutoFresh(sessionId, enabled: on)
                    })) {
                        Label("Hand off when context gets full", systemImage: "arrow.triangle.2.circlepath")
                        Text(handoff.note)
                    }
                    .disabled(!handoff.canChange)
                }
                if connection.state == .connected, connection.notifyRepliesSupported, !connection.isDemo {
                    Toggle(isOn: Binding(get: { summary.notifyReplies }, set: { on in
                        connection.setNotifyReplies(sessionId, on: on)
                    })) {
                        Label("Notify on every reply", systemImage: "bell")
                    }
                }
                if !connection.isDemo {
                    Toggle(isOn: Binding(get: { speaker.autoRead }, set: { on in
                        speaker.autoRead = on
                        if !on { speaker.stop() }
                    })) {
                        Label("Read replies aloud", systemImage: "speaker.wave.2")
                    }
                }
                if !connection.isDemo, summary.acceptsPrompts, summary.status != .done {
                    Toggle(isOn: Binding(get: { summary.worker }, set: { on in
                        connection.setWorker(sessionId, on: on)
                    })) {
                        Label("Takes tasks from the pipeline", systemImage: "checklist")
                    }
                    Toggle(isOn: Binding(get: { walk?.isOn == true }, set: { on in
                        if on { startWalk() } else { walk?.turnOff() }
                    })) {
                        Label {
                            Text("Walk mode")
                            Text("Hear replies, answer by voice")
                        } icon: {
                            Image(systemName: "figure.walk")
                        }
                    }
                }
                #if !targetEnvironment(macCatalyst)
                if connection.usage?.contains(where: { $0.agent == summary.agent }) == true {
                    Button { showUsage = true } label: { Label("Usage limits", systemImage: "gauge.with.dots.needle.33percent") }
                }
                if summary.cwd != nil {
                    Button { showChanges = true } label: { Label("Changes", systemImage: "plusminus") }
                }
                #endif
                Button { showFiles = true } label: { Label("Files", systemImage: "doc.on.doc") }
                if connection.shellSupported, summary.cwd != nil {
                    Button { showOwnTerminal = true } label: {
                        Label("Open terminal here", systemImage: "apple.terminal")
                    }
                }
                #if !targetEnvironment(macCatalyst)
                let others = AskAnother.agents(for: summary)
                // Agents in other repos are listed in a sheet, not here: reading every
                // session in this menu redrew it whenever any agent's status changed,
                // and a menu redrawn under your finger closes or never opens.
                if !others.isEmpty || connection.hasMultipleSessions {
                    Menu {
                        ForEach(others, id: \.self) { a in
                            Section(a.displayName) {
                                Button { _ = connection.sendPrompt(session: sessionId, text: AskAnother.secondOpinion(a)) } label: {
                                    Label("Second opinion", systemImage: "bubble.left.and.bubble.right")
                                }
                            }
                        }
                        if summary.cwd != nil {
                            Button { _ = connection.sendPrompt(session: sessionId, text: AskAnother.review(session: sessionId)) } label: {
                                Label("Review the changes", systemImage: "plusminus")
                            }
                        }
                        Section {
                            Button { showAskPeers = true } label: {
                                Label("In other repos…", systemImage: "folder.badge.person.crop")
                            }
                        }
                    } label: {
                        Label("Ask another agent", systemImage: "person.2")
                    }
                }
                #endif
                if connection.resumeSupported, summary.cwd != nil,
                   machines.all.contains(where: { $0 !== connection && $0.state == .connected && $0.resumeSupported }) {
                    Button { showResume = true } label: {
                        Label("Continue on another Mac…", systemImage: "arrow.right.arrow.left")
                    }
                }
                #if !targetEnvironment(macCatalyst)
                Button { showBrief = true } label: { Label("Goal brief", systemImage: "scope") }
                if summary.hasLiveControls {
                    Button { showTerminal = true } label: { Label("Terminal", systemImage: "terminal") }
                }
                #endif
                if !connection.isDemo {
                    LooksWrongButton()
                }
                if goalBlocker == nil {
                    Button { giveGoal = true } label: { Label("Give a goal…", systemImage: "target") }
                }
                #if targetEnvironment(macCatalyst)
                if let cwd = summary.cwd, MacDesktopActions.localFolderExists(cwd) {
                    Divider()
                    Button { MacDesktopActions.openInFinder(cwd) } label: {
                        Label("Open folder in Finder", systemImage: "folder")
                    }
                    Button { MacDesktopActions.openInTerminal(cwd) } label: {
                        Label("Open folder in Terminal", systemImage: "terminal")
                    }
                }
                #endif
                if summary.behind && summary.inTerminalWrapper {
                    // A wrapper from before an update: the same conversation in a new one.
                    Button { connection.reopenSession(sessionId) } label: {
                        Label {
                            Text("Restart with live terminal")
                            Text(summary.status == .working || summary.status == .needsApproval
                                 ? "Once it's done: it's working now."
                                 : "Resumes this conversation in an up-to-date terminal.")
                        } icon: {
                            Image(systemName: "arrow.clockwise.circle")
                        }
                    }
                    .disabled(summary.status == .working || summary.status == .needsApproval)
                }
                if summary.agentUpdated && summary.inTerminalWrapper {
                    // The agent was upgraded under this session: the same conversation on the new one.
                    Button { connection.reopenSession(sessionId) } label: {
                        Label {
                            Text("Restart: \(summary.agent.displayName) was updated")
                            Text(summary.status == .working || summary.status == .needsApproval
                                 ? "Once it's done: it's working now."
                                 : "Resumes this conversation on the new version.")
                        } icon: {
                            Image(systemName: "arrow.clockwise.circle")
                        }
                    }
                    .disabled(summary.status == .working || summary.status == .needsApproval)
                }
                if summary.outdated && summary.inTerminalWrapper {
                    // Explains why Stop, Terminal and Model are missing here.
                    Button {} label: {
                        Label {
                            Text("Started before an update")
                            Text("End it and start it again for Stop, Terminal and Model.")
                        } icon: {
                            Image(systemName: "arrow.clockwise.circle")
                        }
                    }
                    .disabled(true)
                }
                Divider()
                if summary.canEnd {
                    Button(role: .destructive) { confirmEnd = true } label: {
                        Label("End session", systemImage: "stop.circle")
                    }
                }
                Button(role: .destructive) {
                    connection.stopSharing(sessionId)
                    leave()
                } label: {
                    Label(summary.status == .done ? "Remove" : "Stop sharing", systemImage: "eye.slash")
                }
            } label: {
                #if targetEnvironment(macCatalyst)
                Image(systemName: walk?.isOn == true ? "figure.walk" : speaker.autoRead ? "speaker.wave.2" : "ellipsis")
                #else
                Image(systemName: walk?.isOn == true ? "figure.walk.circle" : speaker.autoRead ? "speaker.wave.2.circle" : "ellipsis.circle")
                #endif
            }
            .help("Session actions")
            .accessibilityLabel("More")
    }
}
