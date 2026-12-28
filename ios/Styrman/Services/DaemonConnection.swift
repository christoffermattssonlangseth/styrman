// The live link to styrd: one WebSocket, the session list, and per-session timelines.
// Reconnects with backoff and resumes each open timeline from its last seq.

import CryptoKit
import Foundation
import MachO
import Observation
#if canImport(UIKit)
import UIKit
#endif
#if os(macOS)
import AppKit
#endif

/// A local peer for the same commands and API requests used by the live connection.
@MainActor
protocol LocalDaemon {
    var host: String { get }
    func start(on connection: DaemonConnection)
    func send(_ message: ClientMsg, on connection: DaemonConnection) -> Bool
    func request(_ path: String, query: [URLQueryItem], method: String, body: Data?,
                 on connection: DaemonConnection) throws -> (Data, Int)
}

/// The WebSocket operations used by the connection loop.
@MainActor
protocol DaemonSocket: AnyObject, Sendable {
    var statusCode: Int? { get }
    func resume()
    func close()
    func receiveText() async throws -> String?
    func write(_ text: String, completion: @escaping @Sendable (Bool) -> Void)
    func ping(completion: @escaping @Sendable (Bool) -> Void)
}

extension URLSessionWebSocketTask: DaemonSocket {
    var statusCode: Int? { (response as? HTTPURLResponse)?.statusCode }

    func close() { cancel(with: .goingAway, reason: nil) }

    func receiveText() async throws -> String? {
        guard case .string(let text) = try await receive() else { return nil }
        return text
    }

    func write(_ text: String, completion: @escaping @Sendable (Bool) -> Void) {
        send(.string(text)) { completion($0 == nil) }
    }

    func ping(completion: @escaping @Sendable (Bool) -> Void) {
        sendPing { completion($0 == nil) }
    }
}

/// One session's work items (its Work strip). An object per session, so a strip
/// observes its own session's items and nothing else.
@MainActor
@Observable
final class SessionWork {
    var items: [WorkItem] = []
    /// What the session (a Lead) waits for, while it does.
    var wait: LeadWait?
    /// A subscription was asked for and no list has come yet: the daemon sends one
    /// only when there are items, so rows still here when it completes are stale.
    @ObservationIgnored var awaitingSubscription = false

    init(items: [WorkItem] = []) { self.items = items }
}

@MainActor
@Observable
final class DaemonConnection {
    enum State: Equatable {
        case unpaired
        case connecting
        case connected
        /// Waiting to retry; the message says why.
        case offline(String)
        /// The token was rejected (device revoked): pair again.
        case unauthorized
    }

    private(set) var state: State = .unpaired {
        didSet {
            trackTrouble()
            logForReports("\(state)")
            if state != .connected { usageReportFresh = false }
        }
    }
    /// For "This looks wrong": the recent connection changes go with a report.
    private func logForReports(_ what: String) {
        ConnectionLog.shared.add(credentials.map { "\($0.host): \(what)" } ?? what)
    }
    /// The usage report arrived on this connection (false again after a drop, until a new one comes).
    private(set) var usageReportFresh = false
    /// The connection has been down for a while (not just a quick reconnect, like
    /// coming back to the app). The UI only shows connection problems when this is set.
    private(set) var troubled = false
    @ObservationIgnored private var troubleTimer: Task<Void, Never>?
    /// How long a connection may be down before the UI says so.
    @ObservationIgnored var troubleDelay: Duration = .seconds(3)
    /// Waits for a burst of `tasks_changed` to settle, then refetches the queue once.
    @ObservationIgnored private var humanTasksRefresh: Task<Void, Never>?
    @ObservationIgnored var humanTasksRefreshDelay: Duration = .milliseconds(300)

    func appResumed() {
        foreground = true
        logForReports("app came to the front")
        if state == .connected {
            reportHealth()
            if let task, probeID == nil { probe(task, eager: true) }
            return
        }
        guard state != .unauthorized, state != .unpaired else { return }
        troubleTimer?.cancel()
        troubleTimer = nil
        troubled = false
        trackTrouble()
        #if DEBUG
        if isFixture { return }
        #endif
        // An attempt in flight (one socket or a race of two) starts over too.
        if task != nil || !racing.isEmpty { reconnectImmediately() } else { retryNow() }
    }

    func appEnteredBackground() {
        foreground = false
        logForReports("app went to the background")
        stopHeartbeat()
        // Time away is not time spent reconnecting, and an app that got this far started fine.
        healthLostAt = nil
        activeLaunchWatch?.settled()
        reportHealth()
    }

    func networkPathChanged() {
        guard loop != nil, state != .unauthorized else { return }
        logForReports("network path changed")
        if state == .connected {
            // iOS reports path updates often (Tailscale alone sends many) while the socket
            // is fine. Check it with a ping instead of dropping it; a dead one fails the ping.
            if let task, probeID == nil { probe(task, eager: true) }
            return
        }
        // Waiting out a backoff: try now. An attempt already in flight is left to finish
        // (or fall back to the local network); restarting it on every update meant a
        // flapping Tailscale kept the app from ever reaching the fallback.
        if let retryDelay {
            backoff = .seconds(1)
            retryDelay.cancel()
        }
    }

    private func trackTrouble() {
        switch state {
        case .connected, .unpaired:
            troubleTimer?.cancel()
            troubleTimer = nil
            troubled = false
        case .unauthorized:
            troubled = true
        case .connecting, .offline:
            guard !troubled, troubleTimer == nil else { return }
            troubleTimer = Task { [weak self] in
                try? await Task.sleep(for: self?.troubleDelay ?? .seconds(3))
                guard let self, !Task.isCancelled else { return }
                self.troubleTimer = nil
                if self.state != .connected { self.troubled = true }
            }
        }
    }
    private(set) var credentials: Credentials?
    @ObservationIgnored private var sessionRows: [SessionSummary] = []
    @ObservationIgnored private var sessionPositions: [String: Int] = [:]
    @ObservationIgnored private var sessionSlots: [String: SummarySlot] = [:]
    private var sessionMembership = 0
    private var sessionListRevision = 0
    private var navigationRevision = 0

    @Observable final class SummarySlot {
        var summary: SessionSummary?
        init(_ summary: SessionSummary) { self.summary = summary }
    }

    /// Full-list consumers observe the batch, while `session(_:)` observes one row.
    var sessions: [SessionSummary] {
        _ = sessionListRevision
        return sessionRows
    }

    /// Agent keyboard targets depend on IDs, folders, and family relationships.
    var sessionsForNavigation: [SessionSummary] {
        _ = navigationRevision
        return sessionRows
    }

    private(set) var hasMultipleSessions = false

    /// Kept separate so the Stop all controls only observe changes to eligibility.
    private(set) var stoppableSessionCount = 0
    private(set) var approvalSessions: [SessionSummary] = []
    private(set) var inboxCandidates: [SessionSummary] = []
    private var checkFailureGroups: [String: ChecksFailureGroup] = [:]
    @ObservationIgnored private var checkFailureExpiryTask: Task<Void, Never>?
    @ObservationIgnored private var checkFailureExpiry: Date?
    private var askingHelpers: [String: SessionSummary] = [:]
    /// The Mac has sent its session list since connecting (empty means really empty).
    private(set) var sessionsLoaded = false
    private(set) var projects: [PinnedProject] = []
    private(set) var projectsSupported = false
    var projectError: String?
    private(set) var host: String = ""
    /// Notes from the Mac (e.g. an agent version Styrman hasn't been checked with).
    private(set) var usageSupported = false
    /// This Mac's Styrman knows ideas (one that predates them refuses the messages).
    private(set) var ideasSupported = true
    /// Goal briefs on this Mac, by lead session.
    private(set) var briefs: [String: Brief] = [:]
    private(set) var briefResendResults: [String: BriefResendResult] = [:]
    private(set) var briefsSupported = true
    /// "While you were away" digest from this Mac.
    private(set) var digest: Digest?
    private(set) var digestSupported = true
    private(set) var catchUp: CatchUpSummary?
    private(set) var daemonHealthWarnings: [String] = []
    /// Set after this Mac was quiet, until dismissed.
    private(set) var quietReport: QuietReport?
    /// What a crash interrupted (owner only): the Recovery card.
    private(set) var recoveryReport: RecoveryReport?
    /// Which Macs this one watches and reports to (owners only).
    @ObservationIgnored private(set) var macWatch: MacWatchInfo?
    /// This Mac's morning brief, once asked for (`requestMorningBrief`).
    private(set) var morningBrief: MorningBrief?
    /// False when this Mac's Styrman predates the morning brief.
    private(set) var morningBriefSupported = true
    /// Per-turn git checkpoints per session (newest first).
    private(set) var checkpoints: [String: [CheckpointInfo]] = [:]
    private(set) var checkpointsSupported = true
    private(set) var resumeSupported = false
    private(set) var notifyRepliesSupported = false
    private(set) var promptRecallSupported = false
    /// You may open a terminal of your own on this machine (the owner; in team mode,
    /// approvers too when the owner allows it).
    private(set) var shellSupported = false
    /// Your open terminals on this machine (oldest first).
    private(set) var shells: [ShellInfo] = []
    /// Terminals that exited or were closed: id → exit status (nil: none).
    private(set) var closedShells: [String: Int?] = [:]
    /// An `openShell` is on its way; its answer (or error) ends it.
    private(set) var openingShell = false
    /// The terminal the last `openShell` opened (the view that asked shows it).
    private(set) var openedShell: ShellInfo?
    /// A code block's "Run in terminal": the session view showing `session`
    /// opens its terminal and types `text` there (not run until Return).
    struct CodeRun: Equatable {
        let session: String
        let text: String
        let id = UUID()
    }
    var codeRun: CodeRun?
    struct ReplyCaptureFeedback: Equatable {
        let session: String
        let message: String
        let id = UUID()
    }
    var replyCaptureFeedback: ReplyCaptureFeedback?
    /// Why the last `openShell` failed.
    private(set) var shellError: String?
    /// Who draws each terminal of your own (its open view).
    @ObservationIgnored private var shellSinks: [String: (_ data: Data, _ full: Bool) -> Void] = [:]
    /// Latest revert preview per session.
    private(set) var revertPreview: [String: RevertPreviewInfo] = [:]
    /// Sessions currently reverting.
    private(set) var reverting: Set<String> = []
    /// Last revert per session (so the UI can offer "Undo revert").
    var lastRevertUndo: [String: (revertedTo: UInt64, undoSeq: UInt64?)] = [:]
    /// Digest requested before the connection finished reconnecting (sent on `.hello`).
    @ObservationIgnored private var pendingDigestSinceMs: Int64?
    private(set) var usage: [UsageProvider]?
    /// Every source per agent (newer Macs); nil from older ones.
    private(set) var budget: Budget?
    private(set) var usageStarts: [UsageStart] = []
    /// Card decks on this Mac (open ones first).
    var decks: [DeckSummary] = []
    var openDecks: [DeckSummary] { decks.filter { $0.state == .open } }
    /// Tasks for people on this Mac (`GET /v1/tasks`: my queue plus team tasks).
    var humanTasks: [TaskSummary] = []
    /// Closed tasks fetched with "Show older", beyond the page `humanTasks` holds.
    var olderClosedTasks: [TaskSummary] = []
    /// A "Show older" answer had no next cursor (or a 400): there is nothing more (or the Mac can't page).
    var olderClosedExhausted = false
    var loadingOlderClosed = false
    /// The daemon's `next_closed_before` for the next "Show older"; nil before the first.
    var olderClosedCursor: String?
    /// Whether this Mac has the task queue: nil until asked, false for an older Mac
    /// (404), whose card decks then list on their own as before.
    var humanTasksSupported: Bool?
    private(set) var warnings: [String] = []
    /// Last error the daemon reported for something this phone asked (shown briefly).
    var lastError: String?
    var startLeadError: String?
    /// Why the Mac refused a goal report's answer, by report id.
    var goalReportErrors: [String: String] = [:]
    /// Set when a session should open (one just started here): the list, over
    /// every machine, opens it.
    var requestedSession: String? {
        didSet { if let id = requestedSession { machines?.request(id, on: self); requestedSession = nil } }
    }
    /// Set from inside a session (say, a helper's chat): the list opens this one on top.
    var pushedSession: String? {
        didSet { if let id = pushedSession { machines?.push(id, on: self); pushedSession = nil } }
    }
    /// The new-session picker's current folder listing.
    private(set) var folders: FolderListing?
    /// Counts every folder listing the Mac sent, even one equal to the last (a
    /// symlink that resolves to the folder already shown changes nothing else).
    private(set) var foldersReceived = 0
    /// Uncommitted changes asked for, per session.
    private(set) var changes: [String: (branch: String?, files: [FileDiff], truncated: Bool, ahead: Int?, review: ChangesReviewInfo?)] = [:]
    /// Sessions with a commit or push on its way.
    private(set) var committing: Set<String> = []
    /// What the last commit or push from the phone did, per session ("Committed abc1234 Fix · pushed").
    var commitResult: [String: String] = [:]
    /// Terminal screens being watched: session → (text, columns).
    private(set) var screens: [String: (text: String, cols: Int)] = [:]
    /// Sessions whose Mac sends the live terminal (its frames arrived).
    private(set) var liveTerminals: Set<String> = []
    /// Who draws each session's live terminal (the open terminal view).
    @ObservationIgnored private var terminalSinks: [String: (_ data: Data, _ full: Bool) -> Void] = [:]
    /// Models each session's agent can be switched to, as asked for.
    private(set) var models: [String: [ModelChoice]] = [:]
    /// Standing rules on this machine (global + per-folder).
    private(set) var rules: [Rule] = []
    private(set) var rulesLoaded = false
    /// The size → model table, once asked for (nil: not yet, or a daemon from before sizes).
    private(set) var sizeTable: SizeTable?
    /// Estimated spend, once asked for (nil: not yet, or a Mac from before it).
    private(set) var usageReport: UsageReport?
    /// The Mac does not know `get_usage_report` / `get_routing` (an older Styrman).
    private(set) var costReportUnsupported = false
    private(set) var routingUnsupported = false
    /// The routing rules and bias, once asked for.
    private(set) var routing: RoutingView?
    /// The Mac's reason for refusing the last routing edit (its validation text).
    private(set) var routingError: String?
    /// A routing edit is on its way: its reply (or error) is for the Routing screen.
    private(set) var routingEditing = false
    @ObservationIgnored private var formRequests: [String: CheckedContinuation<RunFormReply, Error>] = [:]
    @ObservationIgnored private var appPairing: CheckedContinuation<AppPairingCode, Error>?
    @ObservationIgnored private var glanceRequests: [String: CheckedContinuation<String, Error>] = [:]
    private(set) var jobs: JobsSnapshot?
    private(set) var sessionBranches: [SessionBranch] = []
    private(set) var sessionBranchesSupported = false
    private var sessionBranchesUnavailable = false
    private(set) var branchResults: [String: SessionBranchResult] = [:]
    private(set) var pendingBranchActions: Set<String> = []
    private(set) var branchErrors: [String: String] = [:]
    private(set) var jobsSupported = true
    private(set) var workloadSupported = false
    /// The Work list from this Mac (`work_overview`), for the session list's Work
    /// row. Not observed: `Machines` folds every machine's into `workIndex`.
    @ObservationIgnored private(set) var workOverview: WorkOverview?
    private(set) var typeNowSupported = false
    /// The Mac wants to hear which requests are on screen.
    private(set) var requestShownSupported = false
    /// Requests already reported to the Mac: once each.
    @ObservationIgnored private var reportedShown: Set<String> = []
    let workload = WorkloadModel()
    let machine = MachineModel()
    /// This phone may ship here (an owner's, on a Mac that knows how).
    private(set) var shipSupported = false
    let ship = ShipModel()
    private(set) var jobRunDiff: JobRunDiff?
    private(set) var jobReviews: [String: (run: JobRun, message: String)] = [:]

    /// Shared notes and pending proposals on this machine (what rules became).
    private(set) var notes: [Note] = []
    private(set) var notesLoaded = false
    /// False for a Mac whose Styrman predates notes: Rules shows its old rules.
    private(set) var notesSupported = true
    /// Answers cleared with Done on this Mac, by session: the turn (`spokeMs`) each hides.
    private(set) var doneMarks: [String: DoneMark] = [:]
    /// False for a Mac whose Styrman predates shared Done marks: Done stays on this device.
    private(set) var doneSupported = true
    /// True once this Mac has sent its marks: it understands Done.
    private(set) var doneKnown = false
    /// Done taps and Undos made while not connected (or before the Mac answered), sent
    /// once it has sent its marks, so devices don't diverge.
    @ObservationIgnored private var pendingDone: [String: DoneMark] = [:]
    @ObservationIgnored private var pendingUndo: [String: Int64] = [:]
    /// The sailing game's boards, by session (each is its workspace's board).
    private(set) var sailBoards: [String: SailBoard] = [:]
    /// False for a Mac whose Styrman predates the sailing board: the game keeps
    /// only the phone's own best.
    private(set) var sailBoardSupported = true
    /// Your always-allow rules on this machine (approvals that learn).
    private(set) var allowRules: [AllowRule] = []
    private(set) var allowRulesLoaded = false
    /// Whether always-allow rules answer requests here (the switch in Rules).
    private(set) var learnApprovals = true
    /// False for a Mac whose Styrman predates always-allow rules.
    private(set) var allowRulesSupported = true
    /// Whether sessions with no setting of their own hand off when context gets full (daemon-side).
    private(set) var autoFreshDefault = false
    /// "Kapten answers helper questions" on that Mac (daemon-side, off unless the owner turns it on).
    private(set) var leadAnswersEnabled = false
    private(set) var leadAnswersCanEdit = false
    /// The Mac answered `get_lead_answers` (older ones don't know it).
    private(set) var leadAnswersConfirmed = false
    /// This device's push levels, as the Mac last confirmed them; nil when it doesn't have them.
    private(set) var pushPlan: PushPlan?
    /// Levels chosen here that the Mac hasn't confirmed: a connection can drop at any
    /// moment, so they're sent again on the next one.
    @ObservationIgnored private(set) var unconfirmedPushPlan: PushPlan?
    /// The Mac has answered with the value above on this connection.
    private(set) var autoFreshConfirmed = false
    /// This device may change the default (owner only); from the same answer.
    private(set) var autoFreshCanEdit = false
    /// The context percent where that happens; the daemon's long-session setting (60 until it says).
    private(set) var autoFreshContextPercent: Double = 60
    /// False for a Mac whose Styrman predates automatic handoff settings.
    private(set) var autoFreshSettingsSupported = true
    /// Offers to always allow what you just approved, newest last (one per kind).
    private(set) var allowSuggestions: [PendingAllowSuggestion] = []
    /// The Mac keeps answers and says what "Always for this repo" would do (owner only).
    private(set) var savedAnswersSupported = false
    /// What "Always for this repo" would do, by open request id.
    private(set) var alwaysOffers: [String: AlwaysOffer] = [:]
    /// Requests whose offer was asked for on this connection.
    @ObservationIgnored private var askedAlwaysOffers: Set<String> = []
    /// Your saved question answers on this machine.
    private(set) var savedAnswers: [SavedAnswer] = []
    private(set) var savedAnswersLoaded = false
    /// More saved answers to fetch after the ones loaded (`getMoreSavedAnswers`).
    private(set) var savedAnswersNext: Int64?
    /// The page being fetched: nil for the first.
    @ObservationIgnored private var savedAnswersAsked: Int64?
    /// Questions whose saved answer was undone here, by request id.
    private(set) var undoneSavedAnswers: Set<String> = []
    /// Pipeline tasks on this machine, and whether dispatch is paused.
    private(set) var tasks: [PipelineTask] = []
    private(set) var tasksLoaded = false
    private(set) var pipelinePaused = true
    /// Team mode state for this machine (refreshed on connect).
    var needsReauth = false
    private(set) var teamModeSupported = false
    private(set) var isTeamOwner = false
    /// False until the daemon has said whether team mode is on (`refreshTeamState`).
    /// `teamModeSupported == false` alone can also mean "not asked yet".
    private(set) var teamModeKnown = false
    private(set) var teamPeople: [TeamPerson] = []
    private(set) var teamWorkspaces: [TeamWorkspace] = []
    private(set) var adminRequests: [AdminRequest] = []
    /// Active team Inbox claims on this machine.
    var claims: [InboxClaim] = []
    var claimCoverage: [ClaimCoverage]?
    /// The first message of a session being started, shown as pending once it opens.
    @ObservationIgnored private var startPrompt: String?
    @ObservationIgnored private var checkoutPeersSupported = false
    @ObservationIgnored private var checkoutRequests: [String: AsyncStream<[CheckoutPeer]>.Continuation] = [:]
    /// APNs device token (hex), sent to the daemon on every connection.
    @ObservationIgnored var pushToken: String? {
        didSet { if state == .connected { registerPush() } }
    }

    @ObservationIgnored private var timelines: [String: SessionTimeline] = [:]
    @ObservationIgnored private var workBySession: [String: SessionWork] = [:]
    @ObservationIgnored private var cacheLoads: [String: Task<Void, Never>] = [:]
    @ObservationIgnored private var cachedPromptIDs: [String: Set<String>] = [:]
    @ObservationIgnored private var cacheWork: Task<Void, Never>?
    @ObservationIgnored private var subscriptions: [String: UInt64] = [:]
    /// A live event went missing: what arrived after it waits while the Mac is
    /// asked for the missing range.
    private struct LiveRepair {
        var held: [UInt64: (event: Event, frame: Data)] = [:]
        /// The highest event the Mac is known to have.
        var target: UInt64 = 0
        /// The `before_seq` of the page asked for and not yet answered.
        var page: UInt64?
        /// A Mac without history pages sends everything from the cursor again.
        var replayingFrom: UInt64?
        /// A page didn't reach down to the cursor: ask below this next.
        var below: UInt64?
        /// Gives up when the cursor stops moving.
        var watchdog: Task<Void, Never>?
    }
    @ObservationIgnored private var repairs: [String: LiveRepair] = [:]
    @ObservationIgnored var repairTimeout: Duration = .seconds(15)
    /// The most events kept waiting; later ones are asked for again.
    private static let heldLimit = 512
    private static let repairPage: UInt64 = 128
    /// A missing card's event asked for: session → its `before_seq`.
    @ObservationIgnored private var cardFetches: [String: UInt64] = [:]
    @ObservationIgnored private var liveCheckSupported = false
    @ObservationIgnored private var historyWindowsSupported = false
    @ObservationIgnored private var backgroundSubscription: String?
    private struct IncomingWindow {
        let from: UInt64
        let head: UInt64
        var events: [Event] = []
        var frames: [Data] = []
    }
    @ObservationIgnored private var incomingWindows: [String: IncomingWindow] = [:]
    @ObservationIgnored private var cachedWindows: Set<String> = []
    /// Open views can watch the same conversation independently.
    @ObservationIgnored private var watched: [String: Int] = [:]
    /// Recently opened sessions kept subscribed (most recent first) so switching
    /// back doesn't wait on a round trip or flip `isLive`.
    @ObservationIgnored private var recent: [String] = []
    private static let recentLimit = 12
    /// Connected anew: subscribe again when the session list arrives.
    @ObservationIgnored private var resubscribe = false
    @ObservationIgnored private var task: (any DaemonSocket)?
    /// Injected sockets exercise live WebSocket handling without reaching a daemon's HTTP API.
    @ObservationIgnored private let makeSocket: (@MainActor (URLRequest) -> any DaemonSocket)?
    @ObservationIgnored private let eventCache: SessionEventCache
    #if os(iOS)
    @ObservationIgnored private var foreground = false
    private static let coldHistoryTail: UInt32 = 96
    #else
    @ObservationIgnored private var foreground = true
    // The native Mac conversation's Show earlier expands local rows.
    // Use the shared interleaved replay and keep its full history.
    private static let coldHistoryTail: UInt32 = 0
    #endif
    @ObservationIgnored private var heartbeat: Task<Void, Never>?
    @ObservationIgnored private var probeID: UUID?
    /// When the socket last delivered a frame. Frames arriving after a ping prove the
    /// connection is alive even if its pong is still queued behind them (big history).
    @ObservationIgnored private var lastFrameAt: ContinuousClock.Instant?
    @ObservationIgnored var heartbeatInterval: Duration = .seconds(15)
    @ObservationIgnored var pingTimeout: Duration = .seconds(4)
    @ObservationIgnored private var replacement: Task<Void, Never>?
    @ObservationIgnored private var greetedReplacement: RouteWin?
    /// The Mac counts each build's connection health (`build_health_supported` in hello).
    @ObservationIgnored private(set) var buildHealthSupported = false
    /// Pings that got no answer in time since the last `app_health`.
    @ObservationIgnored private var healthMisses = 0
    /// The last ping counted in `healthMisses` (probe, ping within it): its
    /// error and its timeout are one miss.
    @ObservationIgnored private var healthMissNoted: (probe: UUID, ping: Int)?
    /// A hello arrived on the current connection.
    @ObservationIgnored private var healthGreeted = false
    /// When a greeted connection was lost with the app in the foreground.
    @ObservationIgnored private var healthLostAt: ContinuousClock.Instant?
    @ObservationIgnored private var healthSaidLaunch = false
    #if targetEnvironment(macCatalyst) || os(macOS)
    /// The app is the active one on this Mac (`watchMacActive`).
    @ObservationIgnored private var macActive = true
    @ObservationIgnored private var macActiveWatched = false
    #endif
    /// Notices starts that ended early. Tests give their own; connections on
    /// injected sockets have none otherwise.
    @ObservationIgnored var launchWatch: LaunchWatch?
    private var activeLaunchWatch: LaunchWatch? {
        launchWatch ?? (makeSocket == nil && !isDemo ? LaunchWatch.shared : nil)
    }
    @ObservationIgnored private var loop: Task<Void, Never>?
    @ObservationIgnored private var retryDelay: Task<Void, Never>?
    @ObservationIgnored private var backoff: Duration = .seconds(1)
    @ObservationIgnored private let pinner = LanPinner()
    @ObservationIgnored private let session: URLSession
    /// Ephemeral session with no URLCache or disk storage (used by card decks).
    @ObservationIgnored private let ephemeralSession: URLSession
    @ObservationIgnored private let frameDecoder = FrameDecoder()
    @ObservationIgnored private let encoder = JSONEncoder()
    /// How the live connection reaches the Mac (nil while not connected).
    private(set) var route: Route?
    @ObservationIgnored private(set) var activeURL: URL?

    enum Route: Equatable {
        case tailscale
        /// The local-network fallback (Tailscale was unreachable).
        case localNetwork
    }

    /// The machines this one is among (pairing and forgetting go through them).
    @ObservationIgnored weak var machines: Machines?

    @ObservationIgnored private var local: (any LocalDaemon)?
    @ObservationIgnored private var outboxDefaults = UserDefaults.standard
    @ObservationIgnored private var recallDrafts: ComposerDrafts
    var isDemo: Bool { local != nil }

    /// `nil` credentials: a connection about to be paired.
    init(credentials: Credentials?, outboxDefaults: UserDefaults = .standard,
         eventCache: SessionEventCache = .shared,
         recallDrafts: ComposerDrafts = .standard,
         makeSocket: (@MainActor (URLRequest) -> any DaemonSocket)? = nil) {
        self.eventCache = eventCache
        self.makeSocket = makeSocket
        self.recallDrafts = recallDrafts
        let cfg = URLSessionConfiguration.default
        cfg.waitsForConnectivity = false
        cfg.timeoutIntervalForRequest = 15
        self.session = URLSession(configuration: cfg, delegate: pinner, delegateQueue: nil)
        let eph = URLSessionConfiguration.ephemeral
        eph.waitsForConnectivity = false
        eph.timeoutIntervalForRequest = 15
        eph.urlCache = nil
        eph.requestCachePolicy = .reloadIgnoringLocalCacheData
        self.ephemeralSession = URLSession(configuration: eph, delegate: pinner, delegateQueue: nil)
        self.credentials = credentials
        self.outboxDefaults = outboxDefaults
        self.host = credentials?.host ?? ""
        self.state = credentials == nil ? .unpaired : .offline("Not connected yet")
        restoreOutbox()
    }

    convenience init(local: any LocalDaemon, credentials: Credentials? = nil, outboxDefaults: UserDefaults = .standard,
                     recallDrafts: ComposerDrafts = .standard) {
        self.init(credentials: credentials, outboxDefaults: outboxDefaults, recallDrafts: recallDrafts)
        self.local = local
        host = local.host
        state = .connected
        shellSupported = true
        ideasSupported = false
        local.start(on: self)
    }

    /// Feed synthetic responses through the same reducers as daemon responses.
    func receiveLocal(_ message: ServerMsg, frame: Data = Data()) {
        guard isDemo else { return }
        if case .event(let event) = message {
            timeline(for: event.session).isLive = true
        }
        handle(message, frame: frame)
    }

    // MARK: Outbox

    /// A message that hasn't reached the Mac yet, kept on the phone so it survives
    /// the app being quit.
    private struct Unsent: Codable {
        let session: String
        let id: UUID
        let text: String
        let unconfirmed: Bool
        let failed: String?
        var recallEditor: UUID? = nil
        var recallRefusal: String? = nil
    }

    struct RefusedRecall: Identifiable {
        let id: UUID
        let session: String
        let text: String
        let reason: String
    }

    private(set) var refusedRecalls: [RefusedRecall] = []

    private struct RecallKey: Hashable {
        let session: String
        let id: UUID
    }

    @ObservationIgnored private var pendingRecalls: [RecallKey: Unsent] = [:]
    @ObservationIgnored private var recallRetries: [RecallKey: Task<Void, Never>] = [:]

    /// Each machine's outbox apart (session ids are unique, but one machine's
    /// connection mustn't hold another's messages).
    private var outboxKey: String? { credentials.map { "outbox-\($0.deviceId)" } }
    /// Before several machines: the one Mac's outbox.
    private static let oldOutboxKey = "outbox"

    /// Keep each prompt on disk until the Mac takes responsibility for it or refuses it permanently.
    @discardableResult
    func saveOutbox() -> Bool {
        #if DEBUG
        if isFixture { return false }
        #endif
        guard let key = outboxKey else { return false }
        let unsent: [Unsent] = timelines.flatMap { sid, tl in
            tl.pending.compactMap { prompt in
                guard prompt.reviewBatch == nil && !prompt.queued && !prompt.delivered && !prompt.recallRefused else { return nil }
                guard pendingRecalls[RecallKey(session: sid, id: prompt.id)] == nil else { return nil }
                return Unsent(session: sid, id: prompt.id, text: prompt.text,
                              unconfirmed: !prompt.outbox, failed: prompt.failed)
            }
        }
        let refused = refusedRecalls.map {
            Unsent(session: $0.session, id: $0.id, text: $0.text, unconfirmed: false, failed: nil, recallRefusal: $0.reason)
        }
        let all = unsent + Array(pendingRecalls.values) + refused
        if all.isEmpty {
            outboxDefaults.removeObject(forKey: key)
        } else if let data = try? JSONEncoder().encode(all) {
            outboxDefaults.set(data, forKey: key)
        } else {
            return false
        }
        return true
    }

    private func restoreOutbox() {
        pendingRecalls.removeAll()
        refusedRecalls.removeAll()
        guard let key = outboxKey else { return }
        let defaults = outboxDefaults
        if defaults.data(forKey: key) == nil, let old = defaults.data(forKey: Self.oldOutboxKey) {
            defaults.set(old, forKey: key)
            defaults.removeObject(forKey: Self.oldOutboxKey)
        }
        guard let data = defaults.data(forKey: key),
              let all = try? JSONDecoder().decode([Unsent].self, from: data) else { return }
        for u in all {
            let timeline = timeline(for: u.session)
            if let reason = u.recallRefusal {
                refusedRecalls.append(RefusedRecall(id: u.id, session: u.session, text: u.text, reason: reason))
                timeline.keepRefusedRecall(u.id, text: u.text, reason: reason)
            } else if u.recallEditor != nil {
                pendingRecalls[RecallKey(session: u.session, id: u.id)] = u
                timeline.restoreRecall(u.id, text: u.text)
            } else {
                timeline.restore(id: u.id, text: u.text, unconfirmed: u.unconfirmed, failed: u.failed)
            }
        }
    }

    /// Take a message off the phone (Dismiss).
    func dismissPending(session: String, _ id: UUID) {
        let tl = timeline(for: session)
        if let i = refusedRecalls.firstIndex(where: { $0.id == id && $0.session == session }) {
            refusedRecalls.remove(at: i)
            _ = tl.removePending(id)
            saveOutbox()
            return
        }
        if let batch = tl.promptReviewBatch(for: id) {
            if state == .connected && tl.isLive {
                send(.reviewPrompt(session: session, batch: batch, retry: false))
            }
            return
        }
        tl.dismissUnconfirmed(id)
        saveOutbox()
        releaseSubscriptionIfIdle(session)
    }

    // MARK: Pairing

    func pair(with link: PairingLink, deviceName: String, proof: SignInProof? = nil) async throws {
        let creds = try await Pairing.pair(link, deviceName: deviceName, proof: proof)
        try CredentialStore.change { $0.add(creds) }
        disconnect()
        cancelCacheLoads()
        credentials = creds
        host = creds.host
        needsReauth = false
        teamModeSupported = false
        teamModeKnown = false
        claimCoverage = nil
        isTeamOwner = false
        teamPeople = []
        teamWorkspaces = []
        adminRequests = []
        replaceSessions([])
        timelines = [:]
        watched = [:]
        preloaded = []
        recent = []
        usage = nil
        usageSupported = false
        rules = []
        rulesLoaded = false
        jobs = nil
        jobRunDiff = nil
        jobReviews = [:]
        notes = []
        notesLoaded = false
        sailBoards = [:]
        allowRules = []
        allowRulesLoaded = false
        allowSuggestions = []
        alwaysOffers = [:]
        askedAlwaysOffers = []
        savedAnswers = []
        savedAnswersLoaded = false
        savedAnswersNext = nil
        savedAnswersAsked = nil
        undoneSavedAnswers = []
        tasks = []
        tasksLoaded = false
        pipelinePaused = true
        restoreOutbox()
        machines?.adopt(self)
        state = .connecting
        connect()
    }

    func forget() {
        machines?.unlinkMacs(self)
        disconnect()
        cancelCacheLoads()
        if let creds = credentials {
            let machine = creds.deviceId
            queueCacheWork { await $0.forget(machine: machine) }
            try? CredentialStore.change { $0.remove(creds.deviceId) }
            outboxDefaults.removeObject(forKey: "outbox-\(creds.deviceId)")
        }
        credentials = nil
        clearCatchUp()
        pendingRecalls.removeAll()
        refusedRecalls.removeAll()
        replaceSessions([])
        timelines = [:]
        watched = [:]
        preloaded = []
        recent = []
        usage = nil
        usageSupported = false
        rules = []
        rulesLoaded = false
        jobs = nil
        jobRunDiff = nil
        jobReviews = [:]
        notes = []
        notesLoaded = false
        sailBoards = [:]
        allowRules = []
        allowRulesLoaded = false
        allowSuggestions = []
        alwaysOffers = [:]
        askedAlwaysOffers = []
        savedAnswers = []
        savedAnswersLoaded = false
        savedAnswersNext = nil
        savedAnswersAsked = nil
        undoneSavedAnswers = []
        tasks = []
        tasksLoaded = false
        pipelinePaused = true
        needsReauth = false
        teamModeSupported = false
        teamModeKnown = false
        claimCoverage = nil
        isTeamOwner = false
        teamPeople = []
        teamWorkspaces = []
        adminRequests = []
        resetOlderClosedTasks()
        state = .unpaired
        machines?.drop(self)
    }

    // MARK: Connection lifecycle

    func connect() {
        #if DEBUG
        if isFixture { return }
        #endif
        guard credentials != nil, loop == nil, state != .unauthorized else { return }
        activeLaunchWatch?.begin(build: AppBuildInfo.current.id)
        loop = Task { [weak self] in await self?.run() }
    }

    func retryNow() {
        if state == .connected {
            send(.listSessions)
        } else if state != .unauthorized {
            backoff = .seconds(1)
            retryDelay?.cancel()
            connect()
        }
    }

    func disconnect() {
        guard !isDemo else { return }
        stopLoop()
        // Let go on purpose: what follows is not a reconnect to time.
        healthLostAt = nil
        if credentials != nil, state != .unauthorized {
            state = .offline("Disconnected")
            troubleTimer?.cancel()
            troubleTimer = nil
            troubled = false
        }
    }

    private func stopLoop() {
        retryDelay?.cancel()
        retryDelay = nil
        backoff = .seconds(1)
        loop?.cancel()
        loop = nil
        replacement?.cancel()
        replacement = nil
        greetedReplacement?.socket.close()
        greetedReplacement = nil
        task?.close()
        for socket in racing { socket.close() }
        racing.removeAll()
        clearConnection()
    }

    private func clearConnection() {
        stopHeartbeat()
        lastFrameAt = nil
        usageReportFresh = false
        if healthGreeted && healthForeground && healthLostAt == nil { healthLostAt = .now }
        healthGreeted = false
        buildHealthSupported = false
        task = nil
        requestShownSupported = false
        savedAnswersSupported = false
        askedAlwaysOffers = []
        for retry in recallRetries.values { retry.cancel() }
        recallRetries.removeAll()
        activeURL = nil
        route = nil
        subscriptions.removeAll()
        for id in Array(repairs.keys) { dropRepair(id) }
        cardFetches.removeAll()
        incomingWindows.removeAll()
        backgroundSubscription = nil
        openingShell = false
        sessionsLoaded = false
        queueCacheWork { await $0.flushAll() }
        for tl in timelines.values {
            tl.isLive = false
            tl.loadingEarlier = false
            tl.applyPromptReviews([])
            tl.markInFlightUnconfirmed()
        }
        saveOutbox()
        if !permissionAnswers.isEmpty {
            let answers = permissionAnswers
            permissionAnswers.removeAll()
            lastError = "Couldn't confirm your answer reached the Mac. Check the request before trying again."
            for answer in answers.values { answer.failed() }
        }
    }

    private func reconnectImmediately() {
        state = .connecting
        stopLoop()
        connect()
    }

    private func stopHeartbeat() {
        heartbeat?.cancel()
        heartbeat = nil
        probeID = nil
    }

    private func scheduleHeartbeat(for socket: any DaemonSocket,
                                   since activity: ContinuousClock.Instant = .now) {
        guard foreground else { return }
        let deadline = activity + heartbeatInterval
        heartbeat = Task { [weak self, weak socket] in
            do { try await Task.sleep(until: deadline, clock: .continuous) } catch { return }
            guard !Task.isCancelled, let socket else { return }
            self?.probe(socket)
        }
    }

    private func probe(_ socket: any DaemonSocket, id: UUID = UUID(), misses: Int = 0,
                       eager: Bool = false) {
        guard task === socket else { return }
        heartbeat?.cancel()
        probeID = id
        // After 15 seconds of quiet, normally allow another 4 + 5 + 6 seconds.
        // Resume and path changes give the first ping at most 3 seconds.
        let timeout = eager ? min(pingTimeout, .seconds(3)) : pingTimeout + (pingTimeout / 4) * misses
        let sentAt = ContinuousClock.now
        heartbeat = Task { [weak self, weak socket] in
            do { try await Task.sleep(for: timeout) } catch { return }
            guard let self, let socket, self.probeID == id, self.task === socket else { return }
            if let last = self.lastFrameAt, last > sentAt {
                self.finishProbe(socket, activity: last)
                return
            }
            self.noteHealthMiss(id, ping: misses)
            if misses < 2 {
                if misses == 0 { self.startReplacement(for: socket) }
                self.probe(socket, id: id, misses: misses + 1)
            } else if self.greetedReplacement == nil, self.state != .unauthorized {
                self.state = .offline("Connection lost")
                self.clearConnection()
                socket.close()
            }
        }
        socket.ping { [weak self, weak socket] ok in
            Task { @MainActor in
                guard let self, let socket, self.task === socket, self.probeID == id else { return }
                // A late pong from any attempt proves the socket is still alive.
                if ok {
                    self.finishProbe(socket)
                } else if let last = self.lastFrameAt, last > sentAt {
                    self.finishProbe(socket, activity: last)
                } else {
                    self.noteHealthMiss(id, ping: misses)
                    self.startReplacement(for: socket)
                }
            }
        }
    }

    /// One ping that got no answer in time (an error or its timeout), for `app_health`.
    private func noteHealthMiss(_ probe: UUID, ping: Int) {
        if let noted = healthMissNoted, noted.probe == probe, noted.ping == ping { return }
        healthMissNoted = (probe, ping)
        healthMisses += 1
    }

    private func finishProbe(_ socket: any DaemonSocket, activity: ContinuousClock.Instant = .now) {
        stopHeartbeat()
        cancelUngreetedReplacement()
        checkLive()
        scheduleHeartbeat(for: socket, since: activity)
    }

    private func cancelUngreetedReplacement() {
        guard greetedReplacement == nil, state != .unauthorized else { return }
        replacement?.cancel()
        replacement = nil
    }

    /// The last connection that got as far as `hello` went over the local network:
    /// try that first next time instead of waiting for Tailscale to time out.
    @ObservationIgnored private var preferLocal = false

    /// The last Tailscale connection went by the Mac's address, not its name.
    @ObservationIgnored private var preferTailscaleIP = false

    /// One way to the Mac.
    struct RouteCandidate: Equatable, Sendable {
        let url: URL
        /// The local-network fallback: its certificate is pinned, and it gives up sooner.
        let local: Bool
        var timeout: TimeInterval? { local ? 4 : nil }
    }

    /// The order routes are tried in, as before racing: the paired name, then the
    /// Mac's Tailscale address (that first, if it worked last), then the local
    /// network; or the local network first, if the last connection went that way.
    nonisolated static func routeOrder(_ creds: Credentials, lan: LanRoute?, preferLocal: Bool,
                                       preferTailscaleIP: Bool) -> [RouteCandidate] {
        var tailscale = [creds.wsURL] + (creds.tailscaleURLs ?? []).filter { $0 != creds.wsURL }
        if preferTailscaleIP, tailscale.count > 1 { tailscale.append(tailscale.removeFirst()) }
        let remote = tailscale.map { RouteCandidate(url: $0, local: false) }
        let local = (lan?.urls ?? []).map { RouteCandidate(url: $0, local: true) }
        return preferLocal ? local + remote : remote + local
    }

    /// How long the preferred route has to answer before one alternative is tried
    /// alongside it (leaving Wi-Fi shouldn't mean waiting out a dead route).
    @ObservationIgnored var routeHeadStart: Duration = .milliseconds(1500)
    /// A route that hasn't answered by then is given up while another is still
    /// untried: two silent sockets mustn't keep a working third from being tried.
    @ObservationIgnored var routeAnswerDeadline: Duration = .seconds(6)
    /// A claimed route that sent no hello by then is given up while there is
    /// another to try. With nothing else it is kept, as a lone route always was.
    @ObservationIgnored var routeHelloDeadline: Duration = .seconds(5)
    /// The Mac's last hello said it knows route probes (`route_probes_supported`).
    /// Until then routes are tried one at a time, as before: an older Mac would
    /// count every socket that reached it as the phone being there.
    @ObservationIgnored var routeProbesSupported = false
    @ObservationIgnored private var routeHandoffSupported = false
    @ObservationIgnored var handoffDeadline: Duration = .seconds(25)
    /// Sockets of a race still being decided. None of them is `task`: they can't
    /// send anything, and they're closed when the race is stopped.
    @ObservationIgnored private var racing: [any DaemonSocket] = []
    /// Local-network hosts trusted only with the Mac's certificate (for tests).
    var pinnedLanHosts: Set<String> { pinner.pinnedHosts }
    /// The connection's TLS delegate (tests check its certificate decisions).
    var lanPinner: LanPinner { pinner }

    /// The route whose hello arrived first, with the frames read on it (hello last).
    private struct RouteWin {
        let socket: any DaemonSocket
        let route: RouteCandidate
        let frames: [(ServerMsg, Data)]
        let confirmHandoff: Bool
    }

    private enum RaceNews: Sendable {
        /// The Mac accepted the token on this route (`route_ready`).
        case ready(Int)
        case greeted(Int, [(ServerMsg, Data)])
        /// The device is no longer paired (`route_refused`).
        case refused(Int)
        case failed(Int, unauthorized: Bool)
        case headStartOver(Int)
        /// No answer by `routeAnswerDeadline`.
        case silent(Int)
        /// Claimed, but no hello by `routeHelloDeadline`.
        case noHello(Int)
        case handoffExpired(Int)
    }

    nonisolated static let routeProbeHeader = "Styr-Route-Probe"
    nonisolated static let claimRouteFrame = #"{"type":"claim_route"}"#
    nonisolated static let confirmRouteFrame = #"{"type":"confirm_route"}"#

    /// A route probe's own frame (`route_ready` or `route_refused`), told apart
    /// from the connection's messages without decoding one.
    nonisolated static func routeProbeFrame(_ text: String) -> String? {
        guard text.utf8.count < 128,
              let object = try? JSONSerialization.jsonObject(with: Data(text.utf8)) as? [String: Any],
              let type = object["type"] as? String, type == "route_ready" || type == "route_refused"
        else { return nil }
        return type
    }

    /// A probe's "token accepted" (`route_ready`), told apart from a hello without decoding one.
    nonisolated static func isRouteReady(_ text: String) -> Bool {
        routeProbeFrame(text) == "route_ready"
    }

    /// Race the routes, at most two at a time: the first alone for
    /// `routeHeadStart`, then the next alongside it; each that fails, or stays
    /// silent while another is untried, makes room for the next. Every socket is
    /// a probe, so the Mac doesn't count it as the phone being there until it's
    /// claimed. The first route the Mac accepts is claimed, and it wins when its
    /// hello arrives; the others are closed then. A claimed route that fails or
    /// sends no hello in time, while there is another, makes way for it: the next
    /// accepted one is claimed. A 401 or a refusal on any of them stops the race:
    /// the device was revoked.
    private func firstRoute(_ creds: Credentials, _ routes: [RouteCandidate],
                            handoff: Bool = false) async -> RouteWin? {
        // A Mac with the first probe protocol closes older claims on its own.
        // Use plain routes during a handoff to such a Mac.
        let probe = handoff ? (routeHandoffSupported ? "handoff" : nil) : "1"
        let width = probe == nil ? 1 : 2
        let decoder = frameDecoder
        let (news, post) = AsyncStream.makeStream(of: RaceNews.self)
        var open: [Int: any DaemonSocket] = [:]
        var answered: Set<Int> = []
        /// Accepted but not claimed, in the order they answered.
        var waiting: [Int] = []
        var claimed: Int?
        var next = 0
        var headStart: Task<Void, Never>?
        var timers: [Task<Void, Never>] = []
        var winner: (any DaemonSocket)?
        defer {
            headStart?.cancel()
            for timer in timers { timer.cancel() }
            post.finish()
            for socket in open.values where socket !== winner {
                socket.close()
                racing.removeAll { $0 === socket }
            }
        }
        func after(_ delay: Duration, _ item: RaceNews) {
            timers.append(Task {
                do { try await Task.sleep(for: delay) } catch { return }
                post.yield(item)
            })
        }
        func start() {
            let index = next
            next += 1
            let route = routes[index]
            if !open.isEmpty { logForReports("also trying \(route.url.host() ?? "another route")") }
            let socket = openSocket(connectionRequest(creds, route, probe: probe))
            open[index] = socket
            racing.append(socket)
            socket.resume()
            after(routeAnswerDeadline, .silent(index))
            if handoff { after(handoffDeadline, .handoffExpired(index)) }
            Task { @MainActor in
                var frames: [(ServerMsg, Data)] = []
                do {
                    while true {
                        guard let text = try await socket.receiveText() else { continue }
                        switch Self.routeProbeFrame(text) {
                        case "route_ready":
                            post.yield(.ready(index))
                            continue
                        case "route_refused":
                            post.yield(.refused(index))
                            return
                        default:
                            break
                        }
                        // Skip an unreadable frame, as the connection does.
                        guard let decoded = await decoder.decode(text) else { continue }
                        frames.append(decoded)
                        // Only hello makes a route the connection: not an error,
                        // nor a message this app doesn't know.
                        if case .hello = decoded.0 {
                            post.yield(.greeted(index, frames))
                            return
                        }
                    }
                } catch {
                    post.yield(.failed(index, unauthorized: socket.statusCode == 401))
                }
            }
        }
        func claim(_ index: Int) {
            guard let socket = open[index] else { return }
            claimed = index
            socket.write(Self.claimRouteFrame) { ok in
                if !ok { post.yield(.failed(index, unauthorized: false)) }
            }
            after(routeHelloDeadline, .noHello(index))
        }
        func armHeadStart() {
            headStart?.cancel()
            headStart = nil
            guard width == 2, open.count == 1, next < routes.count else { return }
            let delay = routeHeadStart
            let due = next
            headStart = Task {
                do { try await Task.sleep(for: delay) } catch { return }
                post.yield(.headStartOver(due))
            }
        }
        /// Give up on one route and go on with the others; false: none is left.
        func drop(_ index: Int) -> Bool {
            guard let socket = open.removeValue(forKey: index) else { return true }
            socket.close()
            racing.removeAll { $0 === socket }
            waiting.removeAll { $0 == index }
            if claimed == index {
                claimed = nil
                if !waiting.isEmpty { claim(waiting.removeFirst()) }
            }
            if open.isEmpty {
                // Between attempts, as each failed one said before routes raced.
                if !handoff || task == nil { state = .offline("Can't reach \(creds.host)") }
                guard next < routes.count else { return false }
            }
            // The room it leaves goes to the next route at once.
            if open.count < width, next < routes.count { start() }
            armHeadStart()
            return true
        }
        start()
        armHeadStart()
        for await item in news {
            // Stopped (or started over): news from this race changes nothing.
            if Task.isCancelled { return nil }
            switch item {
            case .ready(let index):
                guard open[index] != nil, answered.insert(index).inserted else { continue }
                if claimed == nil { claim(index) } else { waiting.append(index) }
            case .greeted(let index, let frames):
                // The claimed route; or one a Mac served without a claim (it no
                // longer knows probes), which is the connection already.
                guard let socket = open[index] else { continue }
                winner = socket
                racing.removeAll { $0 === socket }
                if index > 0 { logForReports("connected by \(routes[index].url.host() ?? "another route")") }
                let confirm = probe == "handoff" && frames.last.map {
                    Self.helloSays("route_handoff_supported", in: $0.1)
                } == true
                return RouteWin(socket: socket, route: routes[index], frames: frames, confirmHandoff: confirm)
            case .refused(let index):
                guard open[index] != nil else { continue }
                state = .unauthorized
                return nil
            case .failed(let index, let unauthorized):
                guard open[index] != nil else { continue }
                if unauthorized {
                    state = .unauthorized
                    return nil
                }
                if !drop(index) { return nil }
            case .headStartOver(let due):
                // Still only one in flight and nothing else started since.
                guard due == next, open.count == 1, next < routes.count else { continue }
                headStart = nil
                start()
            case .silent(let index):
                // Not a word yet, and a route is still untried: make room for it.
                guard open[index] != nil, !answered.contains(index), next < routes.count else { continue }
                logForReports("no answer by \(routes[index].url.host() ?? "a route")")
                if !drop(index) { return nil }
            case .noHello(let index):
                // Accepted, claimed, then nothing: try another, if there is one.
                guard claimed == index, open[index] != nil, open.count > 1 || next < routes.count else { continue }
                logForReports("no hello by \(routes[index].url.host() ?? "a route")")
                if !drop(index) { return nil }
            case .handoffExpired(let index):
                if !drop(index) { return nil }
            }
        }
        return nil
    }

    private func connectionRequest(_ creds: Credentials, _ route: RouteCandidate, probe: String? = nil) -> URLRequest {
        var req = URLRequest(url: route.url)
        if let timeout = route.timeout { req.timeoutInterval = timeout }
        req.setValue("Bearer \(creds.token)", forHTTPHeaderField: "Authorization")
        req.setValue("1", forHTTPHeaderField: "Styr-Session-Enrichment")
        req.setValue("1", forHTTPHeaderField: "Styr-Prompt-Receipts")
        req.setValue("1", forHTTPHeaderField: "Styr-Terminal-Fallback-Keys")
        req.setValue("1", forHTTPHeaderField: "Styr-Request-Shown")
        req.setValue("1", forHTTPHeaderField: "Styr-Mac-Watch")
        req.setValue("1", forHTTPHeaderField: "Styr-Fast-Hello")
        req.setValue("1", forHTTPHeaderField: "Styr-Daemon-Health")
        if let probe { req.setValue(probe, forHTTPHeaderField: Self.routeProbeHeader) }
        return req
    }

    private func openSocket(_ req: URLRequest) -> any DaemonSocket {
        if let makeSocket { return makeSocket(req) }
        let webSocket = session.webSocketTask(with: req)
        // Older daemons can send a large history in a single frame.
        webSocket.maximumMessageSize = 16 * 1024 * 1024
        return webSocket
    }

    private func routes(for creds: Credentials) -> [RouteCandidate] {
        let lan = LanRoute(credentials: creds)
        if let lan { pinner.pin(lan) }
        return Self.routeOrder(creds, lan: lan, preferLocal: preferLocal,
                               preferTailscaleIP: preferTailscaleIP)
    }

    private func startReplacement(for socket: any DaemonSocket) {
        guard foreground, replacement == nil, let creds = credentials else { return }
        let candidates = routes(for: creds)
        logForReports("checking another connection")
        replacement = Task { [weak self, weak socket] in
            guard let self, let socket, !Task.isCancelled else { return }
            let win = await self.firstRoute(creds, candidates, handoff: true)
            guard !Task.isCancelled else {
                win?.socket.close()
                return
            }
            if let win {
                self.greetedReplacement = win
                // Wake the receive loop so it can consume the greeted replacement.
                if self.task === socket { socket.close() }
            } else if self.task === socket {
                self.replacement = nil
                if self.state == .unauthorized { socket.close() }
            }
        }
    }

    private func run() async {
        while !Task.isCancelled, let creds = credentials {
            state = .connecting
            let routes = routes(for: creds)
            var won: RouteCandidate?
            if routeProbesSupported, routes.count > 1 {
                if let win = await firstRoute(creds, routes) {
                    guard !Task.isCancelled else {
                        win.socket.close()
                        return
                    }
                    if await serve(creds, win.socket, url: win.route.url, frames: win.frames) { won = win.route }
                } else if !Task.isCancelled {
                    clearConnection()
                }
            } else {
                // One route at a time, as before routes raced (a lone route, or a
                // Mac that doesn't know probes).
                for route in routes where !Task.isCancelled {
                    let socket = openSocket(connectionRequest(creds, route))
                    socket.resume()
                    if await serve(creds, socket, url: route.url, frames: []) {
                        won = route
                        break
                    }
                    if state == .unauthorized || replacement != nil { break }
                }
            }
            while !Task.isCancelled, let attempt = replacement {
                if greetedReplacement == nil { await attempt.value }
                guard !Task.isCancelled else { return }
                replacement = nil
                let win = greetedReplacement
                greetedReplacement = nil
                guard let win else { break }
                if task != nil { clearConnection() }
                guard state != .unauthorized else {
                    win.socket.close()
                    break
                }
                if win.confirmHandoff { win.socket.write(Self.confirmRouteFrame) { _ in } }
                if await serve(creds, win.socket, url: win.route.url, frames: win.frames) { won = win.route }
            }
            if Task.isCancelled { break }
            if let won {
                if !won.local { preferTailscaleIP = won.url != creds.wsURL }
                preferLocal = won.local
            } else {
                preferLocal = false
            }
            if state == .unauthorized { break }
            if won != nil { backoff = .seconds(1) }
            let delay = backoff
            let sleeper = Task<Void, Never> {
                try? await Task.sleep(for: delay)
            }
            retryDelay = sleeper
            await sleeper.value
            guard !Task.isCancelled else { return }
            retryDelay = nil
            if !sleeper.isCancelled { backoff = min(delay * 2, .seconds(30)) }
        }
        if !Task.isCancelled { loop = nil }
    }

    /// The connection on the route that won; returns whether it got as far as `hello`.
    /// Only this socket is `task`: it alone subscribes, sends drafts and answers.
    private func serve(_ creds: Credentials, _ socket: any DaemonSocket, url: URL,
                       frames: [(ServerMsg, Data)]) async -> Bool {
        task = socket
        var greeted = false
        func take(_ decoded: ServerMsg, _ frame: Data) {
            if case .hello = decoded {
                if !greeted { scheduleHeartbeat(for: socket) }
                greeted = true
                activeURL = url
                route = (creds.lanURLs ?? []).contains(url) ? .localNetwork : .tailscale
            }
            handle(decoded, frame: frame)
        }
        if !frames.isEmpty { lastFrameAt = .now }
        for (decoded, frame) in frames { take(decoded, frame) }
        do {
            while !Task.isCancelled {
                let text = try await socket.receiveText()
                guard !Task.isCancelled, task === socket else { return greeted }
                if greetedReplacement != nil { break }
                lastFrameAt = .now
                cancelUngreetedReplacement()
                // Decode off the main actor so big history pages don't stall switching.
                // Skip an unreadable frame so it can't cause repeated reconnects.
                guard let text, let (decoded, frame) = await frameDecoder.decode(text) else { continue }
                guard !Task.isCancelled, task === socket else { return greeted }
                if greetedReplacement != nil { break }
                take(decoded, frame)
            }
        } catch {
            guard !Task.isCancelled, task === socket else { return greeted }
            if socket.statusCode == 401 {
                state = .unauthorized
            } else if greetedReplacement == nil, state != .unauthorized {
                state = .offline(greeted ? "Connection lost" : "Can't reach \(creds.host)")
            }
            socket.close()
        }
        if greetedReplacement == nil { clearConnection() }
        return greeted
    }

    /// A `hello` flag this app reads from the frame itself.
    static func helloSays(_ flag: String, in frame: Data) -> Bool {
        (try? JSONSerialization.jsonObject(with: frame) as? [String: Any])?[flag] as? Bool ?? false
    }

    func setWorkOverview(_ overview: WorkOverview?) {
        guard overview != workOverview else { return }
        workOverview = overview
        machines?.workOverviewChanged()
    }

    private func applyHelloExtras(from frame: Data) {
        struct Extra: Decodable {
            let tailscale_urls: [String]?
            let catch_up_since_ms: Int64?
        }
        guard let extra = try? JSONDecoder().decode(Extra.self, from: frame) else { return }
        if let since = extra.catch_up_since_ms, since != catchUp?.sinceMs {
            clearCatchUp()
        }
        // Keep only the Mac's bare Tailscale-address URLs from Hello.
        guard var creds = credentials, let raw = extra.tailscale_urls else { return }
        let urls = raw.compactMap(URL.init(string:)).filter(Self.isTailscaleIP)
        guard !urls.isEmpty, creds.tailscaleURLs != urls else { return }
        creds.tailscaleURLs = urls
        try? CredentialStore.change { $0.update(creds) }
        credentials = creds
    }

    /// Where HTTP calls (uploads, decks, results) go: the live connection's route,
    /// except the Mac's bare Tailscale address. iOS refuses plain HTTP to that
    /// address (App Transport Security only exempts the `ts.net` name and the local
    /// network), so those calls use the paired name, as they did before.
    func httpBase(_ creds: Credentials) -> URL {
        guard let activeURL, !Self.isTailscaleIP(activeURL) else { return creds.httpBase }
        return Credentials.httpBase(of: activeURL)
    }

    nonisolated static func isTailscaleIP(_ url: URL) -> Bool {
        guard url.scheme == "ws", let host = url.host() else { return false }
        let parts = host.split(separator: ".").compactMap { UInt8($0) }
        return parts.count == 4 && parts[0] == 100 && parts[1] & 0xc0 == 64
    }

    /// Keep the Mac's local-network route (it changes with the Wi-Fi address).
    private func remember(_ lan: LanRoute?) {
        guard var creds = credentials, let lan,
              creds.lanURLs != lan.urls || creds.lanCert != lan.cert else { return }
        creds.lanURLs = lan.urls
        creds.lanCert = lan.cert
        try? CredentialStore.change { $0.update(creds) }
        credentials = creds
    }

    /// Take a goal report's decision; `failed` runs if it didn't leave the phone.
    /// A refusal lands in `goalReportErrors`.
    func answerGoalReport(session: String, reportId: String, choice: String,
                          failed: @escaping @MainActor () -> Void) {
        goalReportErrors[reportId] = nil
        guard state == .connected else { return failed() }
        send(.answerGoalReport(session: session, reportId: reportId, choice: choice), failed: failed)
    }

    /// Send a message; `failed` runs (on the main actor) if it didn't leave the phone.
    /// `sent` runs (on the main actor) once it did.
    private func send(_ msg: ClientMsg, failed: (@MainActor () -> Void)? = nil,
                      sent: (@MainActor () -> Void)? = nil) {
        if let local {
            if local.send(msg, on: self) { sent?() } else { failed?() }
            return
        }
        guard let task, let data = try? encoder.encode(msg), let text = String(data: data, encoding: .utf8) else {
            failed?()
            return
        }
        task.write(text) { ok in
            guard let then = ok ? sent : failed else { return }
            Task { @MainActor in then() }
        }
    }

    /// Tell the Mac which build this is and how the connection has been
    /// (`app_health`, for its `styr builds`). `hello`: the first report on a
    /// connection, with the build, the reconnect time and failed starts; later
    /// ones say when the app goes to the background or comes back.
    private func reportHealth(hello: Bool = false) {
        guard buildHealthSupported, !isDemo, state == .connected else { return }
        var build: AppBuild?
        var launch = false
        var reconnectMs: UInt64?
        var launchFailures: Int?
        let lost = healthLostAt
        let watch = activeLaunchWatch
        if hello {
            let current = AppBuildInfo.current
            build = current
            launch = !healthSaidLaunch
            healthSaidLaunch = true
            if let lost {
                reconnectMs = UInt64(max(0, (ContinuousClock.now - lost) / .milliseconds(1)))
            }
            if let watch {
                let failed = watch.failures(of: current.id)
                if failed > 0 { launchFailures = failed }
                // Connected: this start went fine.
                watch.settled()
            }
        }
        healthLostAt = nil
        let misses = healthMisses
        healthMisses = 0
        watchMacActive()
        let (saidLaunch, failures) = (launch, launchFailures)
        send(.appHealth(build: build, foreground: healthForeground, launch: launch, reconnectMs: reconnectMs,
                        heartbeatMisses: misses > 0 ? misses : nil, launchFailures: launchFailures),
             failed: { [weak self] in
                 // It never left: the next connection's first report says it all again.
                 guard let self, hello else { return }
                 if saidLaunch { self.healthSaidLaunch = false }
                 self.healthMisses += misses
                 if let lost, self.healthLostAt.map({ $0 > lost }) ?? true { self.healthLostAt = lost }
             },
             sent: {
                 // Only now are the failed starts the Mac's to keep.
                 if let failures { watch?.reported(failures) }
             })
    }

    /// In the foreground, for the health score: on a Mac, only while the app is
    /// the active one (its connection stays up behind other apps all day).
    private var healthForeground: Bool {
        #if targetEnvironment(macCatalyst) || os(macOS)
        foreground && macActive
        #else
        foreground
        #endif
    }

    /// On a Mac: follow the app becoming active and resigning, once.
    private func watchMacActive() {
        #if targetEnvironment(macCatalyst) || os(macOS)
        guard !macActiveWatched else { return }
        macActiveWatched = true
        #if os(macOS)
        macActive = NSApplication.shared.isActive
        #else
        macActive = UIApplication.shared.applicationState == .active
        #endif
        // AppKit's own notices, by name: a Catalyst app gets them too.
        for (name, active) in [("NSApplicationDidBecomeActiveNotification", true),
                               ("NSApplicationDidResignActiveNotification", false)] {
            NotificationCenter.default.addObserver(forName: Notification.Name(name), object: nil, queue: .main) { [weak self] _ in
                MainActor.assumeIsolated {
                    guard let self, self.macActive != active else { return }
                    self.macActive = active
                    // Time behind other apps is not time spent reconnecting.
                    if !active { self.healthLostAt = nil }
                    self.reportHealth()
                }
            }
        }
        #endif
    }

    /// A card or the waiting bar is showing this open request to the user.
    func reportShown(session: String, request: String) {
        let key = "\(session):\(request)"
        guard requestShownSupported, reportedShown.insert(key).inserted else { return }
        // One that didn't leave is tried again the next time the request is shown.
        send(.requestShown(session: session, id: request)) { [weak self] in
            self?.reportedShown.remove(key)
        }
    }

    func formRequest(_ request: RunFormRequest) async throws -> RunFormReply {
        guard state == .connected else { throw RunFormError(message: "Not connected to your Mac.") }
        let id = "form-" + UUID().uuidString
        let timeout = Task { [weak self] in
            do { try await Task.sleep(for: request.timeout) } catch { return }
            self?.failForm(id, "No reply from the Mac. Check the session list before trying to start again.")
        }
        defer { timeout.cancel() }
        return try await withTaskCancellationHandler {
            try await withCheckedThrowingContinuation { continuation in
                formRequests[id] = continuation
                send(.forms(id: id, request: request)) { [weak self] in
                    self?.failForm(id, "The form request didn't reach the Mac.")
                }
            }
        } onCancel: {
            Task { @MainActor [weak self] in
                self?.formRequests.removeValue(forKey: id)?.resume(throwing: CancellationError())
            }
        }
    }

    /// One still picture of this Mac's screen (a JPEG), asked for now. Never cached.
    func screenGlance() async throws -> Data {
        guard state == .connected else { throw ScreenGlanceError("Your Mac isn't connected.") }
        let id = "glance-" + UUID().uuidString
        // A daemon that doesn't know the message never answers it.
        let timeout = Task { [weak self] in
            do { try await Task.sleep(for: .seconds(10)) } catch { return }
            self?.finishGlance(id, .failure(.needsUpdate))
        }
        defer { timeout.cancel() }
        let image = try await withCheckedThrowingContinuation { continuation in
            glanceRequests[id] = continuation
            send(.requestScreenGlance(requestId: id)) { [weak self] in
                self?.finishGlance(id, .failure(ScreenGlanceError("The request didn't reach the Mac.")))
            }
        }
        let (data, status, _) = try await httpResponse("v1/file/screen-glance/\(image)", ephemeral: true)
        guard status == 200 else { throw ScreenGlanceError("Couldn't load the picture (\(status)).") }
        return data
    }

    /// Owner only: ask the Mac for a one-time code that lets another app in `link.dir` in.
    func approveAppPairing(_ link: PairAppLink) async throws -> AppPairingCode {
        guard state == .connected else { throw AppPairingError("Your Mac isn't connected.") }
        guard appPairing == nil else { throw AppPairingError("Another pairing is waiting for the Mac.") }
        let timeout = Task { [weak self] in
            do { try await Task.sleep(for: .seconds(15)) } catch { return }
            self?.finishAppPairing(.failure(AppPairingError("No reply from the Mac. Update Styrman on it, then try again.")))
        }
        defer { timeout.cancel() }
        return try await withCheckedThrowingContinuation { continuation in
            appPairing = continuation
            send(.approveAppPairing(app: link.app, dir: link.dir, challenge: link.challenge)) { [weak self] in
                self?.finishAppPairing(.failure(AppPairingError("The request didn't reach the Mac.")))
            }
        }
    }

    /// Owner only: tell the Mac the owner refused `link` (audited). Best effort: the app's
    /// callback is opened by the phone whether or not the Mac hears it.
    func denyAppPairing(_ link: PairAppLink) {
        guard state == .connected else { return }
        send(.denyAppPairing(app: link.app, dir: link.dir, challenge: link.challenge))
    }

    private func finishAppPairing(_ result: Result<AppPairingCode, AppPairingError>) {
        appPairing?.resume(with: result.mapError { $0 as Error })
        appPairing = nil
    }

    private func finishGlance(_ id: String, _ result: Result<String, ScreenGlanceError>) {
        glanceRequests.removeValue(forKey: id)?.resume(with: result.mapError { $0 as Error })
    }

    private func failForm(_ id: String, _ message: String) {
        formRequests.removeValue(forKey: id)?.resume(throwing: RunFormError(message: message))
    }

    /// Only the list (`humanTasks`) is refetched; an open task screen keeps its own state.
    func scheduleHumanTasksRefresh() {
        guard humanTasksSupported != false else { return }
        humanTasksRefresh?.cancel()
        humanTasksRefresh = Task { [weak self] in
            try? await Task.sleep(for: self?.humanTasksRefreshDelay ?? .milliseconds(300))
            guard !Task.isCancelled, let self else { return }
            await self.refreshHumanTasks()
        }
    }

    private func refreshAfterInitialList() {
        guard let socket = task else { return }
        Task { @MainActor [weak self, weak socket] in
            guard let self, let socket, self.task === socket else { return }
            if self.shellSupported {
                self.send(.listShells)
                // Terminals on screen get a whole frame again after a reconnect.
                for id in self.shellSinks.keys { self.send(.attachShell(shell: id)) }
            }
            self.send(.getUsageQueue)
            self.registerPush()
            self.sendNotificationSettings()
            for (kind, token) in self.activityTokens {
                self.send(.registerActivityToken(kind: kind, token: token ?? nil))
            }
            self.send(.getIdeas)
            self.send(.getNotes)
            self.send(.getDone)
            self.getJobs()
            self.getSessionBranches()
            self.send(.getBriefs)
            if let sinceMs = self.pendingDigestSinceMs {
                self.pendingDigestSinceMs = nil
                self.send(.getDigest(sinceMs: sinceMs))
            }
            self.sendDiagnostics()
            if self.makeSocket == nil {
                Task { [weak self] in await self?.refreshTeamState() }
                Task { [weak self] in await self?.refreshDecks() }
            }
        }
    }

    private func handleSessionList(_ list: [SessionSummary], awaitingEnrichment: Bool) {
        let available = Set(list.lazy.filter(\.shared).map(\.id))
        if let catchUp {
            if !catchUp.sessionIDs.isSubset(of: available)
                || (catchUp.isCapped && sessionRows.contains { $0.shared && !available.contains($0.id) }) {
                clearCatchUp()
            }
        }
        let busy = awaitingEnrichment ? Set(list.lazy.filter {
            $0.shared && ($0.status == .working || $0.status == .needsApproval)
        }.map(\.id)) : []
        let rows = list.map { summary in
            reconcileMovedPrompts(summary)
            // Keep the metadata already on screen for an unchanged row on reconnect.
            guard awaitingEnrichment, let before = session(summary.id),
                  before.lastSeq == summary.lastSeq, before.updatedMs == summary.updatedMs,
                  before.status == summary.status, before.cwd == summary.cwd,
                  before.project == summary.project, before.shared == summary.shared else { return summary }
            var row = SessionEnrichment(before).applying(to: summary)
            if let activity = before.checkoutActivity, activity.peers.allSatisfy({ busy.contains($0.id) }) {
                row.checkoutActivity = activity
            }
            return row
        }
        for summary in sessionRows where summary.shared && !available.contains(summary.id) {
            sessionBecameUnavailable(summary.id, notifyDaemon: true)
        }
        replaceSessions(rows.sorted { $0.updatedMs > $1.updatedMs })
        sessionsLoaded = true
        preloaded.formIntersection(available)
        recent.removeAll { !available.contains($0) }
        let first = resubscribe
        if first {
            resubscribe = false
            // Older daemons echo an oversized cursor in Subscribed. Their first
            // session snapshot still gives us the actual head before we subscribe.
            for summary in list {
                if let tl = timelines[summary.id],
                   SessionEventCache.needsReset(requested: tl.lastSeq, reported: summary.lastSeq) {
                    resetHistory(summary.id, timeline: tl)
                }
            }
            // An open view can still own a watch for a session that can't receive prompts.
            for (id, tl) in timelines where tl.hasResendable && !available.contains(id) {
                for p in tl.takeResendable() { _ = tl.markFailed(id: p.wireId, "this session is no longer shared") }
                saveOutbox()
            }
        }
        subscribeWanted()
        if first { refreshAfterInitialList() } else { sendDiagnostics() }
    }

    private func handle(_ msg: ServerMsg, frame: Data) {
        switch msg {
        case .hello(_, _, _, let host, let warnings, let usageSupported, let lan, let resumeSupported, let shellSupported, let projectsSupported, let checkoutPeersSupported, let notifyRepliesSupported, let historyWindowsSupported, let promptRecallSupported, let workloadSupported, let typeNowSupported):
            // Asked on every connection: the Mac may have been upgraded since the last one.
            // The Mac sends it again after hello while it still stands.
            quietReport = nil
            recoveryReport = nil
            daemonHealthWarnings = []
            machines?.forgetMacLinkRequests(self)
            macWatch = nil
            autoFreshConfirmed = false
            autoFreshCanEdit = false
            autoFreshSettingsSupported = true
            send(.getAutoFreshDefault)
            leadAnswersConfirmed = false
            leadAnswersCanEdit = false
            send(.getLeadAnswers)
            self.historyWindowsSupported = historyWindowsSupported
            self.promptRecallSupported = promptRecallSupported
            self.typeNowSupported = typeNowSupported
            liveCheckSupported = Self.helloSays("live_check_supported", in: frame)
            self.checkoutPeersSupported = checkoutPeersSupported
            self.notifyRepliesSupported = notifyRepliesSupported
            self.projectsSupported = projectsSupported
            projects = []
            self.shellSupported = shellSupported
            if !shellSupported { shells = [] }
            self.resumeSupported = resumeSupported
            // Routes are cheap and must be kept even if the list never arrives.
            remember(lan)
            applyHelloExtras(from: frame)
            self.usageSupported = usageSupported
            usageStarts = []
            self.host = host
            self.warnings = warnings
            resetOlderClosedTasks()
            state = .connected
            requestShownSupported = Self.helloSays("request_shown_supported", in: frame)
            savedAnswersSupported = Self.helloSays("saved_answers_supported", in: frame)
            routeProbesSupported = Self.helloSays("route_probes_supported", in: frame)
            routeHandoffSupported = Self.helloSays("route_handoff_supported", in: frame)
            healthGreeted = true
            buildHealthSupported = Self.helloSays("build_health_supported", in: frame)
            reportHealth(hello: true)
            self.workloadSupported = workloadSupported
            if Self.helloSays("push_levels_supported", in: frame) {
                send(.getPushPlan)
                sendUnconfirmedPushPlan()
            } else {
                pushPlan = nil
                unconfirmedPushPlan = nil
            }
            if Self.helloSays("work_overview_supported", in: frame) {
                // The daemon answers at once; that list replaces this one.
                send(.workOverviewSubscribe)
            } else {
                setWorkOverview(nil)
            }
            shipSupported = Self.helloSays("ship_supported", in: frame)
            ship.reset()
            if ship.isOpen && shipSupported { send(.shipSubscribe) }
            workload.reset()
            machine.reset() // sent again right after, unless the Mac is fine
            if workload.isOpen && workloadSupported { subscribeWorkload() }
            for key in Array(pendingRecalls.keys) { transmitRecall(key) }
            // Re-subscribe once the list (sent right after hello) says what's still
            // shared: a subscribe to one that's gone is an "unknown session" error.
            resubscribe = true
            ideasSupported = true
            notesSupported = true
            jobsSupported = true
            sessionBranchesUnavailable = false
            sessionBranchesSupported = false
            pendingBranchActions.removeAll()
            branchResults.removeAll()
            branchErrors.removeAll()
            sessionBranches.removeAll()
            sailBoardSupported = true
            briefsSupported = true
            briefResendResults.removeAll()
            digestSupported = true
            morningBriefSupported = true
            checkpointsSupported = true
        case .projects(let list):
            projects = list
        case .sessions(let list):
            handleSessionList(list, awaitingEnrichment: false)
        case .sessionsCore(let list):
            handleSessionList(list, awaitingEnrichment: true)
        case .sessionsEnriched(let items, let checkout):
            let metadata = Dictionary(items.map { ($0.id, $0) }, uniquingKeysWith: { _, latest in latest })
            let rows = sessionRows.map { summary in
                var row = metadata[summary.id]?.applying(to: summary) ?? summary
                if let checkout { row.checkoutActivity = checkout[row.id] }
                return row
            }
            replaceSessions(rows, immediately: false, reorder: false)
        case .checkoutPeers(let id, let peers):
            if let reply = checkoutRequests.removeValue(forKey: id) {
                reply.yield(peers)
                reply.finish()
            }
        case .sessionUpdated(let s):
            let before = session(s.id)
            if !s.shared {
                invalidateCatchUp(removing: s.id)
                if before?.shared == true { sessionBecameUnavailable(s.id, notifyDaemon: true) }
            }
            reconcileMovedPrompts(s)
            if sessionBranchesSupported,
               s.ownBranch != before?.ownBranch || (s.ownBranch != nil && s.status != before?.status) {
                getSessionBranches()
            }
            updateSession(s)
            if s.shared {
                if wantsSubscription(s.id), timelines[s.id]?.isLive != true { subscribe(s.id) }
            } else if before?.shared == true, historyWindowsSupported {
                subscribeWanted()
            }
        case .sessionRemoved(let id):
            invalidateCatchUp(removing: id)
            if session(id)?.ownBranch != nil { getSessionBranches() }
            sessionBecameUnavailable(id, notifyDaemon: false)
            removeSession(id)
            if historyWindowsSupported { subscribeWanted() }
        case .events(let sid, let events):
            applyEvents(events, session: sid, frame: frame)
        case .subscribed(let sid, let lastSeq, let pending):
            settleWork(sid)
            if repairs[sid]?.replayingFrom != nil, subscriptions[sid] == nil, let tl = timelines[sid] {
                finishReplay(sid, timeline: tl, head: lastSeq)
                if tl.isLive { restoreMissingCards(pending, session: sid, timeline: tl) }
            } else if let requested = subscriptions.removeValue(forKey: sid), let tl = timelines[sid] {
                if SessionEventCache.needsReset(requested: requested, reported: lastSeq) {
                    resetHistory(sid, timeline: tl)
                    subscribe(sid)
                    break
                }
                finishSubscription(sid, timeline: tl)
                // A frame of the history itself went missing.
                if tl.isLive, repairs[sid] != nil || (tl.lastSeq > 0 && tl.lastSeq < lastSeq) {
                    repair(sid, timeline: tl, through: lastSeq)
                }
                restoreMissingCards(pending, session: sid, timeline: tl)
            }
        case .liveHeads(let heads):
            for head in heads { compare(head) }
        case .historyWindow(let sid, let from, let head, let events, let complete):
            settleWork(sid)
            guard historyWindowsSupported, subscriptions[sid] == 0, let tl = timelines[sid] else { break }
            var window = incomingWindows.removeValue(forKey: sid) ?? IncomingWindow(from: from, head: head)
            guard window.from == from, window.head == head else { task?.close(); break }
            window.events.append(contentsOf: events)
            window.frames.append(frame)
            guard complete else { incomingWindows[sid] = window; break }
            subscriptions.removeValue(forKey: sid)
            let pending = tl.pending.count
            tl.acceptWindow(window.events, from: from, through: head)
            if tl.pending.count != pending { saveOutbox() }
            if let key = cacheKey(sid) {
                let frames = window.frames
                queueCacheWork { await $0.storeWindow(frames, to: key, head: head) }
            }
            finishSubscription(sid, timeline: tl)
        case .historyPage(let sid, let before, let next, let events):
            if repairs[sid]?.page == before {
                receiveRepairPage(events, session: sid, next: next, frame: frame)
                break
            }
            if cardFetches[sid] == before {
                cardFetches.removeValue(forKey: sid)
                for event in events { timelines[sid]?.restoreCard(event) }
                break
            }
            guard let tl = timelines[sid], tl.isLive, tl.loadingEarlier, tl.historyBefore == before,
                  let socket = task else { break }
            Task { @MainActor [weak self, weak tl, weak socket] in
                guard let self, let tl, let socket else { return }
                let applied = await tl.prependHistory(events, before: before, next: next) {
                    self.task === socket && tl.isLive && tl.loadingEarlier
                }
                guard self.task === socket, tl.isLive else { return }
                guard applied else {
                    if tl.historyBefore == before { tl.loadingEarlier = false }
                    return
                }
                self.saveOutbox()
                if let key = self.cacheKey(sid) {
                    let head = tl.lastSeq
                    self.queueCacheWork { await $0.appendHistoryPage(frame, to: key, head: head) }
                }
                if tl.hasResendable { self.resendPendingPrompts(session: sid) }
                self.releaseSubscriptionIfIdle(sid)
            }
        case .event(let e):
            applyEvents([e], session: e.session, frame: frame)
        case .promptQueued(let sid, let text, _, let id, let at):
            timelines[sid]?.markQueued(text, id: id, at: at ?? .now)
            saveOutbox()
        case .promptDelivered(let sid, let text, let id, let at):
            timelines[sid]?.markDelivered(text, id: id, at: at ?? .now)
            saveOutbox()
        case .promptStatus(let sid, let id, let status):
            timelines[sid]?.applyPromptStatus(status, id: id)
            saveOutbox()
            releaseSubscriptionIfIdle(sid)
        case .promptRecalled(let sid, let id, let recalled, let reason, let retryable):
            guard let uuid = UUID(uuidString: id) else { break }
            let key = RecallKey(session: sid, id: uuid)
            guard let recall = pendingRecalls[key], let editor = recall.recallEditor else { break }
            if recalled && !recallDrafts.restoreRecalled(recall.text, for: sid, editorID: editor, recallID: uuid) {
                timelines[sid]?.finishRecall(id: id, recalled: false, reason: "Couldn't save the draft. Trying again.", retryable: true)
                break
            }
            if !recalled && !retryable {
                let refusal = reason ?? "Couldn't recall the prompt."
                refusedRecalls.append(RefusedRecall(id: uuid, session: sid, text: recall.text, reason: refusal))
                timeline(for: sid).keepRefusedRecall(uuid, text: recall.text, reason: refusal)
            } else {
                timelines[sid]?.finishRecall(id: id, recalled: recalled, reason: reason, retryable: retryable)
            }
            if !retryable {
                recallRetries.removeValue(forKey: key)?.cancel()
                pendingRecalls.removeValue(forKey: key)
                let saved = saveOutbox()
                if recalled && saved && outboxDefaults.synchronize() { recallDrafts.forgetRestoredRecall(uuid) }
                releaseSubscriptionIfIdle(sid)
            }
        case .workOverview(let overview):
            setWorkOverview(overview)
        case .workItems(let sid, let items, let wait):
            let work = work(for: sid)
            work.awaitingSubscription = false
            if work.items != items { work.items = items }
            if work.wait != wait { work.wait = wait }
        case .promptReviews(let sid, let reviews):
            timeline(for: sid).applyPromptReviews(reviews)
            saveOutbox()
            releaseSubscriptionIfIdle(sid)
        case .usage(let providers, let budget):
            usage = providers
            self.budget = budget
        case .folders(let listing):
            folders = listing
            foldersReceived += 1
        case .changes(let sid, let branch, let diff, let truncated, let ahead, let review):
            changes[sid] = (branch, GitChanges.files(diff), truncated, ahead, review)
        case .models(let sid, let list):
            models[sid] = list
        case .committed(let sid, let commit, let pushed):
            committing.remove(sid)
            commitResult[sid] = CommitText.result(commit: commit, pushed: pushed)
        case .rules(let list):
            rules = list
            rulesLoaded = true
        case .sizes(let table):
            sizeTable = table
        case .usageReport(let report):
            usageReport = report
            usageReportFresh = true
        case .routing(let view):
            routing = view
            routingError = nil
            routingEditing = false
        case .sessionBranches(let branches):
            sessionBranches = branches.filter { branchResults[$0.session]?.branch.review == nil }
            sessionBranchesSupported = true
        case .sessionBranchReviewed(let result):
            let session = result.branch.session
            pendingBranchActions.remove(session)
            branchResults[session] = result
            sessionBranches.removeAll { $0.session == session }
            if result.branch.review == nil {
                sessionBranches.append(result.branch)
                if self.session(session) != nil { getChanges(session) }
            } else {
                changes.removeValue(forKey: session)
            }
        case .forms(let id, let reply):
            if case .started = reply { send(.listSessions) }
            formRequests.removeValue(forKey: id)?.resume(returning: reply)
        case .workload(let snapshot):
            workload.receive(snapshot)
        case .machine(let health):
            machine.receive(health)
        case .machineDone(let message):
            machine.finished(message)
        case .ship(let repos):
            ship.receive(repos)
        case .jobs(let snapshot):
            jobs = snapshot
            jobsSupported = true
        case .jobRunReviewed(let run, let message), .jobRunRechecked(let run, let message):
            jobReviews[run.id] = (run, message)
            if let snapshot = jobs {
                jobs = JobsSnapshot(jobs: snapshot.jobs, runs: snapshot.runs.map { $0.id == run.id ? run : $0 },
                                    errors: snapshot.errors, pending: snapshot.pending)
            }
        case .jobRunDiff(let diff):
            jobRunDiff = diff
        case .doneMarks(let list):
            var map: [String: DoneMark] = [:]
            for m in list where m.turnMs >= (map[m.session]?.turnMs ?? 0) { map[m.session] = m }
            doneMarks = map
            doneSupported = true
            doneKnown = true
            flushPendingDone()
        case .notes(let list):
            notes = list
            notesLoaded = true
            notesSupported = true
        case .sailBoard(let board):
            sailBoards[board.session] = board
        case .appPairingCode(let code):
            finishAppPairing(.success(code))
        case .screenGlance(let requestId, let ok, let image, let error):
            if ok, let image {
                finishGlance(requestId, .success(image))
            } else {
                finishGlance(requestId, .failure(ScreenGlanceError(error ?? "Couldn't capture the screen.")))
            }
        case .pushPlan(let plan):
            pushPlan = plan
            if let edit = unconfirmedPushPlan, plan.keeps(edit) { unconfirmedPushPlan = nil }
        case .leadAnswers(let enabled, let canEdit):
            leadAnswersEnabled = enabled
            leadAnswersCanEdit = canEdit
            leadAnswersConfirmed = true
        case .autoFreshDefault(let enabled, let percent, let canEdit):
            autoFreshDefault = enabled
            autoFreshContextPercent = percent
            autoFreshCanEdit = canEdit
            autoFreshConfirmed = true
            autoFreshSettingsSupported = true
        case .allowRules(let list, let enabled):
            allowRules = list
            allowRulesLoaded = true
            learnApprovals = enabled
            allowRulesSupported = true
            // A rule made (here or elsewhere) answers its offer.
            allowSuggestions.removeAll { pending in
                list.contains { $0.repo == pending.suggestion.repo && $0.kind == pending.suggestion.kind && $0.key == pending.suggestion.key }
            }
        case .allowSuggestion(let session, let request, let suggestion):
            allowSuggestions.removeAll { $0.suggestion.identity == suggestion.identity }
            allowSuggestions.append(PendingAllowSuggestion(session: session, request: request, suggestion: suggestion))
        case .alwaysOffer(_, let request, let offer):
            if alwaysOffers[request] != offer { alwaysOffers[request] = offer }
        case .savedAnswers(let list, let next):
            if let before = savedAnswersAsked {
                // A later page: older ones, after those already shown.
                savedAnswers += list.filter { $0.id < before && !savedAnswers.map(\.id).contains($0.id) }
            } else {
                savedAnswers = list
            }
            savedAnswersAsked = nil
            savedAnswersNext = next
            savedAnswersLoaded = true
        case .savedAnswersForgotten(let ids, let request):
            // Only now: the Mac says they are gone.
            savedAnswers.removeAll { ids.contains($0.id) }
            if let request { undoneSavedAnswers.insert(request) }
        case .briefs(let list):
            briefs = Dictionary(list.map { ($0.session, $0) }, uniquingKeysWith: { $1 })
        case .briefResent(let session, let result):
            briefResendResults[session] = result
        case .digest(let sinceMs, let items):
            digest = items.isEmpty ? nil : Digest(sinceMs: sinceMs, items: items)
        case .catchUp(let summary):
            catchUp = !resubscribe && !summary.isEmpty
                && summary.sessionIDs.allSatisfy { session($0)?.shared == true } ? summary : nil
        case .daemonHealth(let warnings):
            daemonHealthWarnings = warnings
        case .quietReport(let report):
            quietReport = report
        case .recovery(let report):
            recoveryReport = report
        case .macWatch(let info):
            macWatch = info
            machines?.linkMacs()
        case .macWatchGrant(let grant):
            machines?.deliver(grant)
        case .morningBrief(let brief):
            morningBrief = brief
        case .ideas(let list):
            if let machine = credentials?.deviceId { IdeasStore.shared.received(list, machine: machine) }
        case .tasks(let list, let paused):
            tasks = list
            pipelinePaused = paused
            tasksLoaded = true
        case .claimsChanged:
            Task { [weak self] in await self?.refreshClaimCoverageAndClaims() }
        case .tasksChanged:
            scheduleHumanTasksRefresh()
        case .checkpoints(let sid, let list):
            checkpoints[sid] = list
        case .revertPreview(let preview):
            revertPreview[preview.session] = preview
        case .reverted(let sid, let seq, let undoSeq):
            reverting.remove(sid)
            lastRevertUndo[sid] = (seq, undoSeq)
            revertPreview[sid] = nil
        case .screen(let sid, let text, let cols):
            screens[sid] = (text, cols)
        case .shellOpened(let info):
            if let index = shells.firstIndex(where: { $0.id == info.id }) { shells[index] = info }
            else { shells.append(info) }
            if openingShell {
                openingShell = false
                lastTerminalFolder = info.cwd
                openedShell = info
            }
        case .shells(let list):
            shells = list
            // One open here that's gone there (styrd restarted): it closed.
            for id in shellSinks.keys where !list.contains(where: { $0.id == id }) && closedShells[id] == nil {
                closedShells[id] = .some(nil)
            }
        case .shellFrame(let id, let data, let full, _, _):
            if let bytes = Data(base64Encoded: data) { shellSinks[id]?(bytes, full) }
        case .shellClosed(let id, let code):
            shells.removeAll { $0.id == id }
            closedShells[id] = .some(code)
        case .terminalFrame(let sid, let data, let full, _, _):
            if !liveTerminals.contains(sid) { liveTerminals.insert(sid) }
            if let bytes = Data(base64Encoded: data) { terminalSinks[sid]?(bytes, full) }
        case .preview(let sid, let text, let status):
            timelines[sid]?.showPreview(text)
            timelines[sid]?.showStatus(status)
        case .usageQueue(let starts):
            usageStarts = starts
        case .startQueued(let start):
            startPrompt = nil
            usageStarts.removeAll { $0.id == start.id }
            usageStarts.insert(start, at: 0)
        case .sessionStarting(let sid):
            // Open it right away; it fills in as the agent starts.
            if let p = startPrompt { timeline(for: sid).addStartupPending(p); startPrompt = nil }
            requestedSession = sid
            send(.listSessions)
        case .error(let message, let id):
            if id == "start-lead" {
                startLeadError = message
                if TeamAPIError.isReauthMessage(message) { needsReauth = true }
                break
            }
            // A refused message says so on its own bubble, with Retry.
            if let id, let failed = timelines.first(where: { $0.value.markFailed(id: id, message) }) {
                if TeamAPIError.isReauthMessage(message) { needsReauth = true }
                saveOutbox()
                releaseSubscriptionIfIdle(failed.key)
                break
            }
            if id == "ship" {
                if ship.isOpen { ship.failed(message) }
                if TeamAPIError.isReauthMessage(message) { needsReauth = true }
                break
            }
            if id == "workload" {
                if workload.isOpen { workload.error = message }
                machine.finished(nil)
                if TeamAPIError.isReauthMessage(message) { needsReauth = true }
                break
            }
            if let id, id.hasPrefix("permission-") {
                let request = String(id.dropFirst("permission-".count))
                if let key = permissionAnswers.keys.first(where: { $0.request == request }) {
                    permissionAnswers.removeValue(forKey: key)?.failed()
                }
                lastError = message
                break
            }
            if let id, id.hasPrefix("goal-report-") {
                goalReportErrors[String(id.dropFirst("goal-report-".count))] = message
                if TeamAPIError.isReauthMessage(message) { needsReauth = true }
                break
            }
            if id == "projects" {
                projectError = message
                if TeamAPIError.isReauthMessage(message) { needsReauth = true }
                break
            }
            if let id, id.hasPrefix("form-") {
                failForm(id, message)
                if TeamAPIError.isReauthMessage(message) { needsReauth = true }
                break
            }
            if message.contains("unknown variant `forms`") {
                for id in Array(formRequests.keys) { failForm(id, "Update Styrman on this Mac to use saved forms.") }
                break
            }
            if appPairing != nil, message.contains("unknown variant `approve_app_pairing`") {
                finishAppPairing(.failure(AppPairingError("This Mac needs a Styrman update to do this.")))
                break
            }
            if appPairing != nil, id == nil || id == "app-pairing" {
                finishAppPairing(.failure(AppPairingError(message)))
                break
            }
            if message.contains("unknown variant `request_screen_glance`") {
                for id in Array(glanceRequests.keys) { finishGlance(id, .failure(.needsUpdate)) }
                break
            }
            if message.contains("unknown variant `get_usage_report`") { costReportUnsupported = true; break }
            if message.contains("unknown variant `get_routing`") || message.contains("unknown variant `set_routing") {
                routingUnsupported = true
                routingEditing = false
                break
            }
            // The Mac refused a routing edit: show its reason on the Routing screen.
            if routingEditing {
                routingError = message
                routingEditing = false
                break
            }
            // A daemon from before sizes: no Size picker, no Settings editor.
            if message.contains("unknown variant `get_sizes`") || message.contains("unknown variant `get_usage_queue`") { break }
            if message.contains("unknown variant `get_session_branches`") {
                sessionBranchesUnavailable = true
                sessionBranchesSupported = false
                break
            }
            if let id, id.hasPrefix("branch-") {
                let session = String(id.dropFirst("branch-".count))
                pendingBranchActions.remove(session)
                branchErrors[session] = message
                if TeamAPIError.isReauthMessage(message) { needsReauth = true }
                break
            }
            if openingShell {
                // The answer to `openShell` (refused, or the folder is gone).
                openingShell = false
                shellError = message
                break
            }
            // A Mac without Lead answers: the setting just stays hidden.
            if Self.leadAnswerMessages.contains(where: { message.contains("unknown variant `\($0)`") }) {
                leadAnswersConfirmed = false
                break
            }
            if Self.autoFreshMessages.contains(where: { message.contains("unknown variant `\($0)`") }) {
                autoFreshSettingsSupported = false
                break
            }
            // A Mac whose Styrman predates always-allow rules: say so in Rules, no alert.
            if Self.allowRuleMessages.contains(where: { message.contains("unknown variant `\($0)`") }) {
                allowRulesSupported = false
                allowRulesLoaded = true
                break
            }
            if Self.newerJobMessages.contains(where: { message.contains("unknown variant `\($0)`") }) {
                lastError = "This Mac’s Styrman is too old for that. Update it to accept jobs files or recheck runs."
                break
            }
            if Self.jobMessages.contains(where: { message.contains("unknown variant `\($0)`") }) {
                jobsSupported = false
                break
            }
            // A Mac whose Styrman predates shared Done marks: Done stays on this device, no alert.
            if ["get_done", "mark_done", "undo_done"].contains(where: { message.contains("unknown variant `\($0)`") }) {
                doneSupported = false
                pendingDone = [:]
                pendingUndo = [:]
                break
            }
            // A Mac whose Styrman predates notes: Rules shows its rules, no alert.
            if Self.noteMessages.contains(where: { message.contains("unknown variant `\($0)`") }) {
                notesSupported = false
                notesLoaded = true
                getRules()
                break
            }
            // A Mac whose Styrman predates the sailing board: the local best only, no alert.
            if message.contains("unknown variant `get_sail_board`") || message.contains("unknown variant `post_sail_run`") {
                sailBoardSupported = false
                break
            }
            // A Mac whose Styrman predates ideas: keep them on the phone, no alert.
            if Self.ideaMessages.contains(where: { message.contains("unknown variant `\($0)`") }) {
                ideasSupported = false
                break
            }
            if message.contains("unknown variant `get_briefs`") || message.contains("unknown variant `set_brief`") {
                briefsSupported = false
                break
            }
            if message.contains("unknown variant `get_digest`") {
                digestSupported = false
                break
            }
            if message.contains("unknown variant `get_morning_brief`") || message.contains("unknown variant `mark_brief_seen`") {
                morningBriefSupported = false
                break
            }
            if message.contains("unknown variant `start_lead`") {
                startLeadError = "Update Styrman on this Mac to start the Lead from the app."
                break
            }
            if message.contains("unknown variant `get_checkpoints`")
                || message.contains("unknown variant `preview_revert`")
                || message.contains("unknown variant `revert_turn`") {
                checkpointsSupported = false
                reverting.removeAll()
                break
            }
            if TeamAPIError.isReauthMessage(message) {
                needsReauth = true
                break
            }
            lastError = message
            // Only a commit's own failure stops its spinner.
            if !message.hasPrefix("unknown session") {
                committing.removeAll()
                reverting.removeAll()
            }
        case .unknown:
            break
        }
    }

    func refreshUsage() {
        if state == .connected && usageSupported { send(.getUsage) }
    }

    func decideUsageStart(_ id: String, choice: UsageStartChoice) {
        if state == .connected { send(.decideStart(id: id, choice: choice)) }
    }

    // MARK: Rules & Pipeline

    /// Ideas to or from this Mac (IdeasStore keeps them).
    func sendIdeas(_ msg: ClientMsg) {
        if ideasSupported { send(msg) }
    }

    /// Sets the goal of the work `session` leads and sends it to `sendTo` (the lead
    /// and its helpers that should hear it). False when this Mac can't keep briefs.
    @discardableResult
    func setBrief(session: String, text: String, sendTo: [String], revision: Int? = nil) -> Bool {
        guard state == .connected, briefsSupported else { return false }
        send(.setBrief(session: session, text: text, sendTo: sendTo, revision: revision))
        return true
    }

    func resendBrief(session: String) {
        guard state == .connected, briefs[session]?.adoption?.resendSupported == true else { return }
        briefResendResults.removeValue(forKey: session)
        send(.resendBrief(session: session))
    }

    /// In team mode only the owner confirms (the daemon enforces it).
    var canConfirmWork: Bool { isTeamOwner || (teamModeKnown && !teamModeSupported) }

    /// The owner confirms (or takes back) a Work item's manual condition. The
    /// item comes back updated.
    func confirmWork(_ item: WorkItem, condition: String, undo: Bool = false) {
        guard state == .connected else { return }
        send(.workConfirm(session: item.session, item: item.id, condition: condition, undo: undo,
                          commit: item.commit))
    }

    func setGoalBudget(session: String, limitCents: Int64?, reservePercent: Int) {
        guard state == .connected, briefs[session]?.goalBudget != nil,
              !teamModeSupported || isTeamOwner else { return }
        send(.setGoalBudget(session: session, limitCents: limitCents, reservePercent: reservePercent))
    }

    /// Allow the goal's permit as shown, or decline or revoke it.
    func setGoalPermit(session: String, permit: String, allow: Bool) {
        guard state == .connected, briefs[session]?.permit?.id == permit,
              !teamModeSupported || isTeamOwner else { return }
        send(.setGoalPermit(session: session, permit: permit, allow: allow))
    }

    /// Ask for the morning brief (since this phone last marked it seen).
    func requestMorningBrief() {
        guard state == .connected, morningBriefSupported else { return }
        send(.getMorningBrief())
    }

    /// The brief was read: the next one starts from now.
    func markBriefSeen() {
        guard state == .connected, morningBriefSupported else { return }
        // Only the night shift goals this brief listed count as looked at.
        send(.markBriefSeen(shift: morningBrief?.shift.map(\.id) ?? []))
    }

    func requestDigest(sinceMs: Int64) {
        guard digestSupported else { return }
        if state == .connected {
            pendingDigestSinceMs = nil
            send(.getDigest(sinceMs: sinceMs))
        } else {
            pendingDigestSinceMs = sinceMs
        }
    }

    func clearDigest() {
        pendingDigestSinceMs = nil
        digest = nil
    }

    func createMacWatch(id: String, host: String) { send(.createMacWatch(id: id, host: host)) }
    func addMacWatcher(_ grant: MacWatchGrant) { send(.addMacWatcher(grant)) }
    func forgetMacWatch(id: String) { send(.forgetMacWatch(id: id)) }

    func dismissQuietReport() {
        guard let report = quietReport else { return }
        quietReport = nil
        send(.dismissQuietReport(id: report.id))
    }

    func dismissRecovery() {
        guard let report = recoveryReport else { return }
        recoveryReport = nil
        send(.dismissRecovery(id: report.id))
    }

    /// Resume a session a crash interrupted: the same conversation in a new terminal.
    func resumeRecovered(_ session: String) {
        guard state == .connected else { lastError = "Not connected to your Mac."; return }
        send(.resumeRecovered(session: session))
    }

    func clearCatchUp() {
        catchUp = nil
    }

    private func invalidateCatchUp(removing id: String) {
        if let catchUp, catchUp.isCapped || catchUp.sessionIDs.contains(id) {
            clearCatchUp()
        }
    }

    private static let ideaMessages = ["get_ideas", "save_idea", "delete_idea"]
    private static let noteMessages = ["get_notes", "add_note", "edit_note", "delete_note",
                                       "accept_note", "dismiss_note", "propose_note"]
    private static let allowRuleMessages = ["get_allow_rules", "add_allow_rule", "delete_allow_rule",
                                            "snooze_allow_suggestion", "set_learn_approvals"]

    private static let autoFreshMessages = ["get_auto_fresh_default", "set_auto_fresh_default"]
    private static let leadAnswerMessages = ["get_lead_answers", "set_lead_answers", "undo_lead_answer"]

    private static let jobMessages = ["get_jobs", "run_job_now", "pause_job", "approve_job_run",
                                      "discard_job_run", "get_job_run_diff"]
    /// Newer than the first jobs messages: a Mac without them still has jobs.
    private static let newerJobMessages = ["accept_jobs_file", "recheck_job_run"]

    func getSessionBranches() {
        guard state == .connected, !sessionBranchesUnavailable else { return }
        send(.getSessionBranches)
    }

    func reviewSessionBranch(_ branch: SessionBranch, action: SessionBranchAction) {
        guard state == .connected, canManageJobs(in: branch.repo),
              pendingBranchActions.insert(branch.session).inserted else { return }
        branchErrors.removeValue(forKey: branch.session)
        send(.reviewSessionBranch(session: branch.session, action: action)) { [weak self] in
            self?.pendingBranchActions.remove(branch.session)
            self?.branchErrors[branch.session] = "The branch request didn't reach the Mac. Try again."
        }
    }

    func openWorkload() {
        if workload.open() && workloadSupported && state == .connected { subscribeWorkload() }
    }

    func closeWorkload() {
        if workload.close() && workloadSupported && state == .connected { send(.workloadUnsubscribe) }
    }

    func openShip() {
        if ship.open() && shipSupported && state == .connected { send(.shipSubscribe) }
    }

    func closeShip() {
        if ship.close() && shipSupported && state == .connected { send(.shipUnsubscribe) }
    }

    func acceptShip(_ card: ShipRepo) {
        sendShip(.acceptShip(repo: card.repo, sha256: card.sha256))
    }

    /// The owner put things right after a failed undo.
    func clearShip(_ card: ShipRepo) {
        guard let run = card.run, run.kept != nil else { return }
        sendShip(.clearShip(repo: card.repo, run: run.id))
    }

    /// Ship what the card shows, at exactly those commits.
    func startShip(_ card: ShipRepo) {
        guard card.canShip else { return }
        sendShip(.startShip(repo: card.repo, sha256: card.sha256, baseCommit: card.baseCommit,
                            items: card.items.map { ShipPick(id: $0.id, commit: $0.commit) }))
    }

    private func sendShip(_ message: ClientMsg) {
        guard shipSupported, state == .connected, !ship.pending else { return }
        ship.began()
        send(message) { [weak self] in
            self?.ship.failed("The request didn't reach the Mac. Try again.")
        }
    }

    private func subscribeWorkload() {
        send(.workloadSubscribe) { [weak self] in
            self?.workload.error = "Couldn't load the workload queue."
        }
    }

    func sendWorkloadAction(_ action: ClientMsg) {
        guard workload.isOpen, workloadSupported, state == .connected else { return }
        workload.error = nil
        send(action) { [weak self] in
            self?.workload.error = "The workload request didn't reach the Mac."
        }
    }

    /// End idle helpers or shut down idle simulators, once the owner confirmed.
    func sendMachineAction(_ action: ClientMsg) {
        guard workloadSupported, state == .connected, !machine.pending else { return }
        machine.began()
        send(action) { [weak self] in
            self?.machine.finished("The request didn't reach the Mac. Try again.")
        }
    }

    func getJobs() {
        #if DEBUG
        if isFixture { return }
        #endif
        guard state == .connected, jobsSupported else { return }
        send(.getJobs())
    }

    func canManageJobs(in repo: String) -> Bool {
        !teamModeSupported || isTeamOwner || canManageWorkspaceRules(for: repo)
    }

    func sendJobAction(_ message: ClientMsg, repo: String) {
        guard state == .connected, jobsSupported, canManageJobs(in: repo) else { return }
        send(message) { [weak self] in self?.lastError = "The job request didn't reach the Mac. Try again." }
    }

    func getJobRunDiff(_ run: String) {
        guard state == .connected, jobsSupported else { return }
        jobRunDiff = nil
        send(.getJobRunDiff(run: run)) { [weak self] in self?.lastError = "Couldn't request the diff. Try again." }
    }

    // MARK: Sailing board

    /// Ask for the board of `session`'s workspace (answered with `sailBoard`).
    func getSailBoard(session: String) {
        #if DEBUG
        if isFixture { return }
        #endif
        guard state == .connected, sailBoardSupported else { return }
        send(.getSailBoard(session: session))
    }

    /// The board for `session`, once the Mac has said there is one.
    func sailBoard(for session: String) -> SailBoard? {
        sailBoards[session].flatMap { $0.exists ? $0 : nil }
    }

    /// A finished run: kept on the session's workspace board, and only when there
    /// is one (no team mode or no workspace: it stays on the phone).
    func postSailRun(session: String, miles: Double, coins: Int) {
        guard state == .connected, sailBoardSupported, sailBoard(for: session) != nil,
              miles.isFinite, miles >= 0 else { return }
        send(.postSailRun(session: session, miles: miles, coins: coins))
    }

    // MARK: Always-allow rules

    func getAllowRules() {
        #if DEBUG
        if isFixture { return }
        #endif
        guard state == .connected else { return }
        send(.getAllowRules)
    }

    /// The offer to always allow what was just approved in `session`, if any.
    func allowSuggestion(for session: String) -> PendingAllowSuggestion? {
        allowSuggestions.last { $0.session == session }
    }

    /// "Always allow": the Mac answers these requests in this repo from now on.
    func acceptAllowSuggestion(_ pending: PendingAllowSuggestion) {
        guard state == .connected else { lastError = "Not connected to \(host.isEmpty ? "your Mac" : host)."; return }
        let s = pending.suggestion
        send(.addAllowRule(repo: s.repo, kind: s.kind, key: s.key))
        allowSuggestions.removeAll { $0.suggestion.identity == s.identity }
    }

    /// "Not now": offered again only after more approvals.
    func snoozeAllowSuggestion(_ pending: PendingAllowSuggestion) {
        let s = pending.suggestion
        allowSuggestions.removeAll { $0.suggestion.identity == s.identity }
        guard state == .connected else { return }
        send(.snoozeAllowSuggestion(repo: s.repo, kind: s.kind, key: s.key))
    }

    func deleteAllowRule(_ rule: AllowRule) {
        guard state == .connected else { lastError = "Not connected to \(host.isEmpty ? "your Mac" : host)."; return }
        allowRules.removeAll { $0.id == rule.id }
        send(.deleteAllowRule(id: rule.id))
    }

    func setAllowRuleWorktrees(_ rule: AllowRule, on: Bool) {
        guard state == .connected else { lastError = "Not connected to \(host.isEmpty ? "your Mac" : host)."; return }
        send(.setAllowRuleWorktrees(id: rule.id, on: on))
    }

    func setLearnApprovals(_ on: Bool) {
        guard state == .connected else { lastError = "Not connected to \(host.isEmpty ? "your Mac" : host)."; return }
        learnApprovals = on
        send(.setLearnApprovals(on: on))
    }

    // MARK: Always for this repo, saved answers

    /// Ask the Mac what "Always for this repo" would do for an open request: once
    /// per request and connection. Nothing for a Mac that doesn't keep answers.
    func requestAlwaysOffer(session: String, request: String) {
        #if DEBUG
        if isFixture { return }
        #endif
        guard savedAnswersSupported, state == .connected, askedAlwaysOffers.insert(request).inserted else { return }
        send(.getAlwaysOffer(session: session, request: request)) { [weak self] in
            self?.askedAlwaysOffers.remove(request)
        }
    }

    func alwaysOffer(for request: String) -> AlwaysOffer? {
        savedAnswersSupported ? alwaysOffers[request] : nil
    }

    /// The first page of saved answers (the newest).
    func getSavedAnswers() {
        #if DEBUG
        if isFixture { return }
        #endif
        guard savedAnswersSupported, state == .connected else { return }
        savedAnswersAsked = nil
        send(.getSavedAnswers(before: nil))
    }

    /// The next page, when the Mac said there is one.
    func getMoreSavedAnswers() {
        guard savedAnswersSupported, state == .connected, let next = savedAnswersNext, savedAnswersAsked == nil else { return }
        savedAnswersAsked = next
        send(.getSavedAnswers(before: next)) { [weak self] in self?.savedAnswersAsked = nil }
    }

    /// The row goes when the Mac says it forgot it (`savedAnswersForgotten`); a
    /// refusal is shown as an error and the row stays.
    func forgetSavedAnswer(_ answer: SavedAnswer) {
        guard state == .connected else { lastError = "Not connected to \(host.isEmpty ? "your Mac" : host)."; return }
        send(.forgetSavedAnswer(id: answer.id)) { [weak self] in
            self?.lastError = "That didn't reach the Mac. The saved answer is still there."
        }
    }

    /// "Undo" on a question the Mac answered from a saved answer: it asks again
    /// next time. The agent keeps the answer it got. The card says "Forgotten"
    /// once the Mac confirms (`savedAnswersForgotten`).
    func undoSavedAnswer(session: String, request: String) {
        guard state == .connected else { lastError = "Not connected to \(host.isEmpty ? "your Mac" : host)."; return }
        send(.undoSavedAnswer(session: session, request: request)) { [weak self] in
            self?.lastError = "Undo didn't reach the Mac. The saved answer is still there."
        }
    }

    // MARK: Done marks

    /// Save Done for the answer that finished at `turnMs`, on the Mac, for every device.
    func markDone(session: String, turnMs: Int64, failedRun: String? = nil) {
        #if DEBUG
        if isFixture { return }
        #endif
        guard doneSupported else { return }
        pendingUndo[session] = nil
        guard state == .connected, doneKnown else {
            pendingDone[session] = DoneMark(session: session, turnMs: turnMs, failedRun: failedRun)
            return
        }
        send(.markDone(session: session, turnMs: turnMs, failedRun: failedRun))
    }

    func undoDone(session: String, turnMs: Int64? = nil) {
        #if DEBUG
        if isFixture { return }
        #endif
        guard doneSupported else { return }
        // Never sent: just forget it.
        if let queued = pendingDone[session], turnMs == nil || queued.turnMs == turnMs {
            pendingDone[session] = nil
            return
        }
        guard state == .connected, doneKnown else {
            if let turnMs { pendingUndo[session] = turnMs }
            return
        }
        send(.undoDone(session: session, turnMs: turnMs))
    }

    private func flushPendingDone() {
        guard state == .connected else { return }
        let undo = pendingUndo, done = pendingDone
        pendingUndo = [:]
        pendingDone = [:]
        for (session, turn) in undo { send(.undoDone(session: session, turnMs: turn)) }
        for (_, mark) in done { send(.markDone(session: mark.session, turnMs: mark.turnMs, failedRun: mark.failedRun)) }
    }

    // MARK: Notes

    func getNotes() {
        #if DEBUG
        if isFixture { return }
        #endif
        guard state == .connected else { return }
        send(.getNotes)
    }

    /// Agents' (and team members') proposals waiting for a decision, newest first.
    var noteProposals: [Note] { NoteBook.proposals(notes) }

    /// Whether this phone may add, edit and decide notes here (team members only propose).
    var canDecideNotes: Bool {
        let me = credentials.flatMap { creds in
            teamPeople.first { p in p.devices.contains { $0.id == creds.deviceId } }
        }
        return NoteBook.canDecide(teamMode: teamModeSupported, isOwner: isTeamOwner, role: me?.role)
    }

    private func sendNote(_ msg: ClientMsg) -> Bool {
        guard state == .connected else { lastError = "Not connected to \(host.isEmpty ? "your Mac" : host)."; return false }
        send(msg)
        return true
    }

    /// Add a note (`scope` empty: everywhere); team members propose it instead.
    func addNote(scope: String, text: String, pinned: Bool = false) {
        let text = text.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !text.isEmpty else { return }
        _ = sendNote(canDecideNotes ? .addNote(scope: scope, text: text, pinned: pinned)
                                    : .proposeNote(scope: scope, text: text))
    }

    func editNote(_ note: Note, text: String? = nil, pinned: Bool? = nil) {
        let text = text?.trimmingCharacters(in: .whitespacesAndNewlines)
        if let text, text.isEmpty { return deleteNote(note) }
        guard sendNote(.editNote(id: note.id, text: text, pinned: pinned, revision: note.revision)) else { return }
        replaceNote(note.id) { old in
            Note(id: old.id, scope: old.scope, text: text ?? old.text, by: old.by, agent: old.agent,
                 session: old.session, createdMs: old.createdMs, updatedMs: old.updatedMs,
                 pinned: pinned ?? old.pinned, proposed: old.proposed, revision: old.revision)
        }
    }

    func deleteNote(_ note: Note) {
        guard sendNote(.deleteNote(id: note.id, revision: note.revision)) else { return }
        notes.removeAll { $0.id == note.id }
    }

    /// Add a proposal, as it is or with the user's `text`.
    func acceptNote(_ note: Note, text: String? = nil) {
        let text = text?.trimmingCharacters(in: .whitespacesAndNewlines)
        guard sendNote(.acceptNote(id: note.id, text: text == note.text ? nil : text, revision: note.revision)) else { return }
        replaceNote(note.id) { old in
            Note(id: old.id, scope: old.scope, text: text ?? old.text, by: old.by, agent: old.agent,
                 session: old.session, createdMs: old.createdMs, updatedMs: old.updatedMs,
                 pinned: old.pinned, proposed: false, revision: old.revision)
        }
    }

    func dismissNote(_ note: Note) {
        guard sendNote(.dismissNote(id: note.id, revision: note.revision)) else { return }
        notes.removeAll { $0.id == note.id }
    }

    /// Optimistic local change; the Mac's `notes` message follows.
    private func replaceNote(_ id: Int64, _ change: (Note) -> Note) {
        if let i = notes.firstIndex(where: { $0.id == id }) { notes[i] = change(notes[i]) }
    }

    func getRules() {
        #if DEBUG
        if isFixture { return }
        #endif
        guard state == .connected else { return }
        send(.getRules)
    }

    /// Empty `text` deletes the rule for `scope`.
    /// The size → model table (answered with `sizes`).
    func getSizes() {
        guard state == .connected else { return }
        send(.getSizes)
    }

    func setSize(agent: AgentKind, size: TaskSize, model: String, effort: String?) {
        guard state == .connected else { lastError = "Not connected to \(host.isEmpty ? "your Mac" : host)."; return }
        send(.setSize(agent: agent, size: size, model: model, effort: effort))
    }

    func resetSizes(agent: AgentKind? = nil) {
        guard state == .connected else { return }
        send(.resetSizes(agent: agent))
    }

    /// Estimated spend for the Usage screen (answered with `usageReport`).
    func getUsageReport() {
        guard state == .connected else { return }
        send(.getUsageReport(tzOffsetMinutes: TimeZone.current.secondsFromGMT() / 60))
    }

    func getRouting() {
        guard state == .connected else { return }
        send(.getRouting)
    }

    func setRoutingRule(kind: WorkKind, agent: AgentKind, model: String, effort: String) {
        guard state == .connected else { routingError = "Not connected to \(host.isEmpty ? "your Mac" : host)."; return }
        routingError = nil
        routingEditing = true
        send(.setRoutingRule(kind: kind, agent: agent, model: model, effort: effort))
    }

    func setRoutingBias(_ bias: RoutingBias) {
        guard state == .connected else { routingError = "Not connected to \(host.isEmpty ? "your Mac" : host)."; return }
        routingError = nil
        routingEditing = true
        send(.setRoutingBias(bias))
    }

    func resetRouting() {
        guard state == .connected else { routingError = "Not connected to \(host.isEmpty ? "your Mac" : host)."; return }
        routingError = nil
        routingEditing = true
        send(.resetRouting)
    }

    func clearRoutingError() { routingError = nil }

    func setRule(scope: String, text: String, revision: Int64? = nil) {
        guard state == .connected else { lastError = "Not connected to \(host.isEmpty ? "your Mac" : host)."; return }
        send(.setRule(scope: scope, text: text, revision: revision))
    }

    func listTasks() {
        guard state == .connected else { return }
        send(.listTasks)
    }

    func addTask(folder: String, text: String) {
        guard state == .connected else { lastError = "Not connected to \(host.isEmpty ? "your Mac" : host)."; return }
        send(.addTask(folder: folder, text: text))
    }

    func updateTask(id: String, text: String? = nil, position: Int? = nil) {
        guard state == .connected else { return }
        send(.updateTask(id: id, text: text, position: position))
    }

    func cancelTask(id: String) {
        guard state == .connected else { return }
        send(.cancelTask(id: id))
    }

    func requeueTask(id: String) {
        guard state == .connected else { return }
        send(.requeueTask(id: id))
    }

    func setPipelinePaused(_ paused: Bool) {
        guard state == .connected else { return }
        pipelinePaused = paused
        send(.setPipelinePaused(paused: paused))
    }

    func setNotifyReplies(_ session: String, on: Bool) {
        guard state == .connected, notifyRepliesSupported else { return }
        send(.setNotifyReplies(session: session, on: on))
    }

    /// Mark or unmark a session as taking queued tasks from the pipeline.
    func setWorker(_ session: String, on: Bool) {
        guard state == .connected else { return }
        if var summary = self.session(session) {
            summary.worker = on
            updateSession(summary)
        }
        send(.setWorker(session: session, on: on))
    }

    // MARK: Timelines

    /// A session's timeline if one is loaded; unlike `timeline(for:)`, never
    /// creates one or starts loading history (safe to call from a view's body).
    func existingTimeline(for id: String) -> SessionTimeline? { timelines[id] }

    /// The subscription completed without a work list: none now.
    private func settleWork(_ id: String) {
        guard let work = workBySession[id], work.awaitingSubscription else { return }
        work.awaitingSubscription = false
        if !work.items.isEmpty { work.items = [] }
        if work.wait != nil { work.wait = nil }
    }

    /// A session's work items (empty until the daemon sends some). Creating the
    /// holder changes nothing observed, so a view's body may call this.
    func work(for id: String) -> SessionWork {
        if let w = workBySession[id] { return w }
        let w = SessionWork()
        workBySession[id] = w
        return w
    }

    func timeline(for id: String) -> SessionTimeline {
        if let t = timelines[id] { return t }
        let t = SessionTimeline(sessionId: id)
        t.isLive = isDemo
        timelines[id] = t
        loadHistory(id, timeline: t)
        return t
    }

    func watch(_ id: String) {
        watched[id, default: 0] += 1
        if !sessionsLoaded || session(id)?.shared == true { touchRecent(id) }
        let alreadyLive = timeline(for: id).isLive
        if state == .connected, !alreadyLive { subscribe(id) }
    }

    func unwatch(_ id: String) {
        guard let count = watched[id] else { return }
        watched[id] = count > 1 ? count - 1 : nil
        // Keep recently opened sessions subscribed (up to `recentLimit`), so
        // switching away and back is instant even for Done sessions.
        if session(id)?.shared == true { touchRecent(id) }
    }

    /// Record `id` as most-recently-opened and drop any evicted tail that isn't
    /// still watched or preloaded.
    private func touchRecent(_ id: String) {
        recent.removeAll { $0 == id }
        recent.insert(id, at: 0)
        while recent.count > Self.recentLimit {
            let evicted = recent.removeLast()
            releaseSubscriptionIfIdle(evicted)
        }
    }

    /// Sessions whose conversation is fetched before you open them (the active ones
    /// plus a few newest finished ones).
    @ObservationIgnored private var preloaded: Set<String> = []

    /// Keep the conversations of `ids` loaded and live; drop the ones no longer in it.
    func preload(_ ids: [String]) {
        let want = Set(ids)
        let removed = preloaded.subtracting(want)
        let new = want.subtracting(preloaded)
        preloaded = want
        for id in removed { releaseSubscriptionIfIdle(id) }
        if historyWindowsSupported {
            subscribeWanted()
            return
        }
        for id in ids where new.contains(id) {
            _ = timeline(for: id)
            subscribe(id)
        }
    }

    private func hasSubscriptionOwner(_ id: String) -> Bool {
        watched[id] != nil || preloaded.contains(id) || recent.contains(id)
    }

    private func wantsSubscription(_ id: String) -> Bool {
        hasSubscriptionOwner(id) || timelines[id]?.hasResendable == true
    }

    private func releaseSubscriptionIfIdle(_ id: String) {
        guard let timeline = timelines[id], timeline.isLive, !hasSubscriptionOwner(id),
              !timeline.hasOutstandingPrompt, repairs[id] == nil else { return }
        unsubscribe(id)
    }

    private func unsubscribe(_ id: String) {
        guard !isDemo else { return }
        // Let the outstanding acknowledgement distinguish this request from a
        // new watch of the same session on this socket.
        if subscriptions[id] == nil { send(.unsubscribe(session: id)) }
        dropRepair(id)
        cardFetches.removeValue(forKey: id)
        timelines[id]?.isLive = false
        timelines[id]?.loadingEarlier = false
    }

    private func subscribeWanted() {
        let watched = Set(self.watched.keys)
        let wanted = watched.union(recent).union(preloaded)
            .union(timelines.keys.filter { timelines[$0]?.hasResendable == true })
        for id in watched { subscribe(id) }
        for id in wanted.subtracting(watched) where session(id)?.status == .needsApproval
            || timelines[id]?.hasResendable == true { subscribe(id) }
        for id in recent { subscribe(id) }
        for id in wanted.subtracting(recent) { subscribe(id) }
    }

    private func subscribe(_ id: String) {
        guard state == .connected, sessionsLoaded, let socket = task, let summary = session(id),
              summary.shared,
              wantsSubscription(id), subscriptions[id] == nil else { return }
        let background = historyWindowsSupported && watched[id] == nil
            && summary.status != .needsApproval && timelines[id]?.hasResendable != true
        if background, let active = backgroundSubscription, active != id { return }
        let tl = timeline(for: id)
        guard !tl.isLive else { return }
        if background { backgroundSubscription = id }
        guard cacheLoads[id] == nil else { return }
        if cachedPromptIDs[id] != nil,
           SessionEventCache.needsReset(requested: tl.lastSeq, reported: summary.lastSeq) {
            resetHistory(id, timeline: tl)
        }
        if tl.historyBefore != nil, !historyWindowsSupported || Self.coldHistoryTail == 0 {
            resetHistory(id, timeline: tl)
        }
        let since = tl.lastSeq
        subscriptions[id] = since
        workBySession[id]?.awaitingSubscription = true
        let tail: UInt32? = historyWindowsSupported ? (since == 0 ? Self.coldHistoryTail : 0) : nil
        let promptIDs = promptRecallSupported ? tl.pendingStatusIDs : []
        send(.subscribe(session: id, sinceSeq: since, tail: tail, background: background,
                        promptIDs: promptIDs)) { [weak self, weak socket] in
            guard let self, let socket, self.task === socket else { return }
            socket.close() // Retry the subscription on a fresh socket.
        }
    }

    private func finishSubscription(_ id: String, timeline: SessionTimeline) {
        if backgroundSubscription == id { backgroundSubscription = nil }
        if let ids = cachedPromptIDs.removeValue(forKey: id) {
            for id in ids { timeline.dropPending("", promptId: id) }
            saveOutbox()
        }
        guard hasSubscriptionOwner(id) || timeline.hasOutstandingPrompt else {
            send(.unsubscribe(session: id))
            if historyWindowsSupported { subscribeWanted() }
            return
        }
        timeline.isLive = true
        timeline.cursorKnown = true
        if watched[id] == nil {
            Task(priority: .utility) { @MainActor [weak self, weak timeline] in
                await Task.yield()
                guard let self, let timeline, self.watched[id] == nil else { return }
                let status = self.session(id)?.status
                let textFirst = self.historyWindowsSupported
                    && ((UserDefaults.standard.object(forKey: TextFirst.key) as? Bool) ?? TextFirst.defaultOn)
                timeline.warmHistory(textFirst: textFirst, working: status == .working || status == .needsApproval)
            }
        }
        if cachedWindows.remove(id) != nil { requestEarlierHistory(id) }
        resendPendingPrompts(session: id)
        if historyWindowsSupported { subscribeWanted() }
    }

    @discardableResult
    func requestEarlierHistory(_ id: String) -> Bool {
        // The Mac serves one page at a time: a repair goes first.
        guard historyWindowsSupported, repairs[id] == nil,
              let tl = timelines[id], tl.isLive, let before = tl.historyBefore else { return false }
        if tl.loadingEarlier { return true }
        tl.loadingEarlier = true
        send(.getHistoryPage(session: id, beforeSeq: before, limit: 128)) { [weak tl, weak self, weak socket = task] in
            guard let self, self.task === socket else { return }
            tl?.loadingEarlier = false
        }
        return true
    }

    // MARK: Disk history

    private func cacheKey(_ id: String) -> SessionEventCache.Key? {
        credentials.map { .init(machine: $0.deviceId, session: id) }
    }

    private func queueCacheWork(_ operation: @escaping @Sendable (SessionEventCache) async -> Void) {
        let previous = cacheWork
        cacheWork = Task.detached { [eventCache] in
            _ = await previous?.value
            await operation(eventCache)
        }
    }

    private func cancelCacheLoads() {
        for load in cacheLoads.values { load.cancel() }
        cacheLoads.removeAll()
        cachedPromptIDs.removeAll()
        cachedWindows.removeAll()
    }

    private func loadHistory(_ id: String, timeline: SessionTimeline) {
        guard let key = cacheKey(id) else { return }
        let previous = cacheWork
        cacheLoads[id] = Task { [weak self, weak timeline] in
            _ = await previous?.value
            guard !Task.isCancelled else { return }
            guard let cache = self?.eventCache else { return }
            let history = await cache.load(key)
            guard !Task.isCancelled, let self, let timeline, self.timelines[id] === timeline else { return }
            self.cacheLoads.removeValue(forKey: id)
            if history.head > 0, !self.sessionsLoaded ||
                !SessionEventCache.needsReset(requested: history.head, reported: self.session(id)?.lastSeq ?? history.head) {
                timeline.restoreHistory(history.events, before: history.before, through: history.head)
                if history.before != nil { self.cachedWindows.insert(id) }
                let pending = Set(timeline.pending.map(\.wireId))
                self.cachedPromptIDs[id] = pending.isEmpty ? [] : Set(history.events.compactMap {
                    if case .userMessage(_, _, let promptId?) = $0.kind, pending.contains(promptId) { return promptId }
                    return nil
                })
            } else if history.head > 0 {
                self.queueCacheWork { await $0.remove(key) }
            }
            self.subscribe(id)
            if self.backgroundSubscription == id, !self.wantsSubscription(id) {
                self.backgroundSubscription = nil
                self.subscribeWanted()
            }
        }
    }

    /// Requests already re-pulled because the Mac listed them as open but the local
    /// timeline had no card for them (once each, so a card it can't show doesn't loop).
    @ObservationIgnored private var restoredCards: Set<String> = []

    /// An open question or approval the Mac reports but this phone's timeline lacks
    /// (cache gap, a reconnect): reload the session's history so the card reappears.
    func restoreMissingCards(_ pending: [PendingCard], session sid: String, timeline tl: SessionTimeline) {
        let missing = pending.filter { $0.session == sid && !tl.hasPermission($0.request) }
        guard let first = missing.first, restoredCards.insert(first.request).inserted else { return }
        resetHistory(sid, timeline: tl)
        tl.isLive = false
        subscribe(sid)
    }

    private func resetHistory(_ id: String, timeline: SessionTimeline) {
        dropRepair(id)
        cardFetches.removeValue(forKey: id)
        cachedPromptIDs.removeValue(forKey: id)
        cachedWindows.remove(id)
        timeline.resetHistory()
        if let key = cacheKey(id) { queueCacheWork { await $0.remove(key) } }
    }

    private func sessionBecameUnavailable(_ id: String, notifyDaemon: Bool) {
        if notifyDaemon, subscriptions[id] != nil || timelines[id]?.isLive == true {
            send(.unsubscribe(session: id))
        }
        // A mounted view still owns its watch. Only the transport and recent
        // eligibility go away, so a later shared summary can subscribe again.
        preloaded.remove(id)
        recent.removeAll { $0 == id }
        subscriptions.removeValue(forKey: id)
        incomingWindows.removeValue(forKey: id)
        // No longer shared (or gone): its Work strip goes with it.
        if let work = workBySession[id], !work.items.isEmpty { work.items = [] }
        if backgroundSubscription == id { backgroundSubscription = nil }
        cacheLoads.removeValue(forKey: id)?.cancel()
        if let timeline = timelines[id] {
            resetHistory(id, timeline: timeline)
        } else if let key = cacheKey(id) {
            queueCacheWork { await $0.remove(key) }
        }
    }

    private func applyEvents(_ events: [Event], session id: String, frame: Data, advance: Bool = true) {
        guard let tl = timelines[id], tl.isLive || subscriptions[id] != nil else { return }
        let before = tl.lastSeq
        // The part that follows on from what's here; the rest waits for the gap.
        var ready: [(event: Event, frame: Data)] = []
        var late: [Event] = []
        var next = before
        for event in events where event.seq > next {
            // No position yet: history may start anywhere.
            if isDemo || (next == 0 && !tl.cursorKnown) || event.seq == next + 1 {
                ready.append((event, frame))
                next = event.seq
            } else {
                late.append(event)
            }
        }
        var drained = false
        if !late.isEmpty || repairs[id] != nil {
            var repair = repairs[id] ?? LiveRepair()
            for (event, _) in ready { repair.held.removeValue(forKey: event.seq) }
            for event in late {
                repair.held[event.seq] = (event, frame)
                repair.target = max(repair.target, event.seq)
            }
            while let kept = repair.held.removeValue(forKey: next + 1) {
                ready.append(kept)
                next = kept.event.seq
                drained = true
            }
            while repair.held.count > Self.heldLimit, let last = repair.held.keys.max() {
                repair.held.removeValue(forKey: last)
            }
            repairs[id] = repair
        }
        applyContiguous(ready.map(\.event), session: id, timeline: tl)
        cache(ready, session: id, timeline: tl, after: before,
              asReceived: late.isEmpty && !drained ? frame : nil)
        if advance, repairs[id] != nil, tl.isLive, subscriptions[id] == nil {
            advanceRepair(id, timeline: tl)
        }
    }

    private func applyContiguous(_ events: [Event], session id: String, timeline tl: SessionTimeline) {
        let before = tl.lastSeq
        let pendingCount = tl.pending.count
        tl.apply(events)
        if pendingCount != tl.pending.count {
            saveOutbox()
            releaseSubscriptionIfIdle(id)
        }
        if !permissionAnswers.isEmpty {
            for event in events where event.seq > before {
                if case .permissionResolved(let request, _, _, _) = event.kind {
                    permissionAnswers.removeValue(forKey: .init(session: id, request: request))
                }
            }
        }
    }

    /// Append what was just applied to the disk history. A frame that arrived in
    /// order goes as it is; events put back together are written as one `events` frame.
    private func cache(_ applied: [(event: Event, frame: Data)], session id: String, timeline tl: SessionTimeline,
                       after before: UInt64, asReceived: Data?) {
        let after = tl.lastSeq
        guard after > before, let key = cacheKey(id) else { return }
        guard let frame = asReceived ?? Self.eventsFrame(id, applied) else { return }
        queueCacheWork { await $0.append(frame, to: key, after: before, through: after) }
    }

    private static func eventsFrame(_ session: String, _ applied: [(event: Event, frame: Data)]) -> Data? {
        var sources: [Data: [UInt64: Any]] = [:]
        var events: [Any] = []
        for (event, frame) in applied {
            if sources[frame] == nil {
                let message = (try? JSONSerialization.jsonObject(with: frame)) as? [String: Any]
                let raw = (message?["events"] as? [[String: Any]])
                    ?? (message?["event"] as? [String: Any]).map { [$0] } ?? []
                sources[frame] = Dictionary(raw.compactMap { object in
                    (object["seq"] as? NSNumber).map { ($0.uint64Value, object as Any) }
                }, uniquingKeysWith: { _, latest in latest })
            }
            guard let object = sources[frame]?[event.seq] else { return nil }
            events.append(object)
        }
        return try? JSONSerialization.data(withJSONObject: ["type": "events", "session": session, "events": events])
    }

    // MARK: Live repair

    /// Ask the Mac where the live sessions stand: a lost last event, or closed
    /// approval, shows up only this way (nothing after it arrives).
    private func checkLive() {
        guard state == .connected, liveCheckSupported else { return }
        let ids = timelines.filter { $0.value.isLive && subscriptions[$0.key] == nil }.map(\.key).sorted()
        // The Mac looks at 64 per message.
        for start in stride(from: 0, to: ids.count, by: 64) {
            send(.checkLive(sessions: Array(ids[start..<min(start + 64, ids.count)])))
        }
    }

    private func compare(_ head: LiveHead) {
        let id = head.session
        guard let tl = timelines[id], tl.isLive, subscriptions[id] == nil else { return }
        if repairs[id] != nil {
            let target = max(repairs[id]?.target ?? 0, head.lastSeq)
            repairs[id]?.target = target
        } else if tl.cursorKnown, head.lastSeq > tl.lastSeq {
            repair(id, timeline: tl, through: head.lastSeq)
        } else if head.lastSeq == tl.lastSeq {
            // Only a gap that stayed open can leave a closed card showing.
            if tl.historyIncomplete { tl.retireCards(notIn: Set(head.openRequests.map(\.request))) }
            fetchMissingCard(head.openRequests, session: id, timeline: tl)
        }
    }

    /// One card per check, by its event alone: reloading would move the reader.
    private func fetchMissingCard(_ open: [PendingCard], session id: String, timeline tl: SessionTimeline) {
        guard historyWindowsSupported, !tl.loadingEarlier, cardFetches[id] == nil,
              let card = open.first(where: {
                  $0.seq > 0 && $0.seq <= tl.lastSeq && !tl.hasPermission($0.request)
                      && !restoredCards.contains($0.request)
              }) else { return }
        restoredCards.insert(card.request)
        cardFetches[id] = card.seq + 1
        send(.getHistoryPage(session: id, beforeSeq: card.seq + 1, limit: 1))
    }

    private func repair(_ id: String, timeline tl: SessionTimeline, through head: UInt64) {
        var repair = repairs[id] ?? LiveRepair()
        repair.target = max(repair.target, head)
        repairs[id] = repair
        advanceRepair(id, timeline: tl)
    }

    /// Ask for the next missing range, on the same socket and keeping what's on
    /// screen; end once the cursor has caught up.
    private func advanceRepair(_ id: String, timeline tl: SessionTimeline) {
        guard var repair = repairs[id] else { return }
        if repair.held.isEmpty, tl.lastSeq >= repair.target {
            dropRepair(id)
            releaseSubscriptionIfIdle(id)
            return
        }
        guard repair.page == nil, repair.replayingFrom == nil, let socket = task else { return }
        // A "Show earlier" or card still on its way is dropped: the Mac keeps one.
        tl.loadingEarlier = false
        cardFetches.removeValue(forKey: id)
        let message: ClientMsg
        if historyWindowsSupported {
            if let below = repair.below, below <= tl.lastSeq + 1 { repair.below = nil }
            let before = min(repair.held.keys.min() ?? repair.target + 1, repair.below ?? .max,
                             tl.lastSeq + Self.repairPage + 1)
            repair.page = before
            message = .getHistoryPage(session: id, beforeSeq: before,
                                      limit: UInt32(max(1, before - tl.lastSeq - 1)))
        } else {
            repair.replayingFrom = tl.lastSeq
            message = .subscribe(session: id, sinceSeq: tl.lastSeq)
        }
        if repair.watchdog == nil { repair.watchdog = watchRepair(id, timeline: tl) }
        repairs[id] = repair
        send(message) { [weak self, weak socket] in
            guard let self, let socket, self.task === socket else { return }
            socket.close()
        }
    }

    private func receiveRepairPage(_ events: [Event], session id: String, next: UInt64, frame: Data) {
        guard let tl = timelines[id], let before = repairs[id]?.page else { return }
        repairs[id]?.page = nil
        let cursor = tl.lastSeq
        applyEvents(events, session: id, frame: frame, advance: false)
        guard var repair = repairs[id] else { return }
        if next > cursor + 1 {
            // Cut to size from the newest end: the rest is below.
            guard next < before else { return giveUp(id, timeline: tl) }
            repair.below = next
            repairs[id] = repair
        } else if tl.lastSeq + 1 < before {
            // The page covered the hole and the event isn't in it: it can't be had.
            tl.acceptGap(through: min(repair.held.keys.min() ?? before, before) - 1)
            forgetCache(id)
            applyEvents([], session: id, frame: frame, advance: false)
        }
        advanceRepair(id, timeline: tl)
    }

    private func watchRepair(_ id: String, timeline: SessionTimeline) -> Task<Void, Never> {
        let timeout = repairTimeout
        return Task { [weak self, weak timeline] in
            var cursor = timeline?.lastSeq ?? 0
            while true {
                do { try await Task.sleep(for: timeout) } catch { return }
                guard !Task.isCancelled, let self, let timeline, self.repairs[id] != nil else { return }
                if timeline.lastSeq == cursor { return self.giveUp(id, timeline: timeline) }
                cursor = timeline.lastSeq
            }
        }
    }

    private func finishReplay(_ id: String, timeline tl: SessionTimeline, head: UInt64) {
        guard let from = repairs[id]?.replayingFrom else { return }
        if SessionEventCache.needsReset(requested: from, reported: head) {
            resetHistory(id, timeline: tl)
            tl.isLive = false
            subscribe(id)
            return
        }
        let target = max(head, repairs[id]?.held.keys.max() ?? 0)
        repairs[id]?.target = target
        if repairs[id]?.held.isEmpty == false || tl.lastSeq < head {
            giveUp(id, timeline: tl)
        } else {
            advanceRepair(id, timeline: tl)
        }
    }

    /// The Mac couldn't send it, or didn't answer: show what did arrive, say so,
    /// and don't ask for it again.
    private func giveUp(_ id: String, timeline tl: SessionTimeline) {
        guard let repair = repairs[id] else { return }
        dropRepair(id)
        for seq in repair.held.keys.sorted() where seq > tl.lastSeq {
            guard let kept = repair.held[seq] else { continue }
            applyContiguous([kept.event], session: id, timeline: tl)
        }
        tl.acceptGap(through: repair.target)
        forgetCache(id)
        releaseSubscriptionIfIdle(id)
    }

    private func dropRepair(_ id: String) {
        repairs.removeValue(forKey: id)?.watchdog?.cancel()
    }

    /// The disk history can't have holes: start it over at the next full load.
    private func forgetCache(_ id: String) {
        if let key = cacheKey(id) { queueCacheWork { await $0.remove(key) } }
    }

    func session(_ id: String) -> SessionSummary? {
        if let slot = sessionSlots[id] { return slot.summary }
        _ = sessionMembership
        return nil
    }

    func helperAsking(_ id: String) -> SessionSummary? { askingHelpers[id] }

    func checkFailureGroup(session: String, brief: ChecksBrief) -> ChecksFailureGroup? {
        guard let key = brief.failure?.key, state == .connected,
              let group = checkFailureGroups[key],
              group.expiresAt > .now,
              group.members.contains(where: { $0.id == session && $0.brief.run == brief.run }) else { return nil }
        return group
    }

    func canAskAboutCheckFailure(_ group: ChecksFailureGroup) -> Bool {
        let member = group.earliest
        guard checkFailureGroup(session: member.id, brief: member.brief) == group,
              let session = session(member.id), session.shared, session.acceptsPrompts,
              session.checks?.run == member.brief.run,
              session.status != .done, session.status != .unknown else { return false }
        if session.viewerOwnsSession { return true }
        guard let person = currentTeamPerson else { return false }
        return claim(for: .session, itemId: member.id)?.claimedBy == person.id
    }

    private func publishCheckFailureGroups() {
        let now = Date.now
        let groups = ChecksFailureGroup.grouped(sessionRows.compactMap { ChecksFailureGroup.Member($0, now: now) })
        if groups != checkFailureGroups { checkFailureGroups = groups }

        let expiry = groups.values.map(\.expiresAt).min()
        guard expiry != checkFailureExpiry else { return }
        checkFailureExpiryTask?.cancel()
        checkFailureExpiry = expiry
        checkFailureExpiryTask = expiry.map { deadline in
            Task { [weak self] in
                do { try await Task.sleep(for: .seconds(max(0, deadline.timeIntervalSinceNow))) }
                catch { return }
                self?.checkFailureExpiry = nil
                self?.publishCheckFailureGroups()
            }
        }
    }

    /// Publish once for all the summary changes collected by Machines.
    func publishSessionChanges() {
        var approvals: [SessionSummary] = []
        var inbox: [SessionSummary] = []
        var helpers: [String: SessionSummary] = [:]
        for summary in sessionRows {
            if summary.shared && summary.status.needsUser {
                if summary.status == .needsApproval { approvals.append(summary) }
                if summary.status == .needsApproval || (summary.helperOf == nil && !summary.worker) {
                    inbox.append(summary)
                }
            }
            if summary.status == .needsApproval, let parent = summary.helperOf,
               helpers[parent].map({ $0.updatedMs < summary.updatedMs }) ?? true {
                helpers[parent] = summary
            }
        }
        if approvals != approvalSessions { approvalSessions = approvals }
        if inbox != inboxCandidates { inboxCandidates = inbox }
        if helpers != askingHelpers { askingHelpers = helpers }
        publishCheckFailureGroups()
        sessionListRevision &+= 1
    }

    private func sessionsDidChange(immediately: Bool, reorder: Bool = true) {
        let multiple = sessionRows.count > 1
        if multiple != hasMultipleSessions { hasMultipleSessions = multiple }
        if let machines {
            machines.sessionsChanged(on: self, immediately: immediately, reorder: reorder)
        } else {
            publishSessionChanges()
        }
    }

    private func replaceSessions(_ rows: [SessionSummary], immediately: Bool = true, reorder: Bool = true) {
        guard rows != sessionRows else { return }
        let previousPositions = sessionPositions
        let sameIDOrder = rows.count == sessionRows.count
            && zip(rows, sessionRows).allSatisfy { $0.id == $1.id }
        let navigationChanged = !sameIDOrder
            || zip(rows, sessionRows).contains { Self.navigationChanged(from: $0, to: $1) }
        sessionRows = rows
        if !sameIDOrder {
            sessionPositions = Dictionary(rows.enumerated().map { ($0.element.id, $0.offset) },
                                          uniquingKeysWith: { first, _ in first })
            for id in previousPositions.keys where sessionPositions[id] == nil {
                sessionSlots.removeValue(forKey: id)?.summary = nil
            }
        }
        for (id, index) in sessionPositions {
            let summary = rows[index]
            if let slot = sessionSlots[id] {
                if slot.summary != summary { slot.summary = summary }
            } else {
                sessionSlots[id] = SummarySlot(summary)
            }
        }
        if !sameIDOrder, previousPositions.keys != sessionPositions.keys { sessionMembership &+= 1 }
        if navigationChanged { navigationRevision &+= 1 }
        let count = sessionPositions.values.count { rows[$0].isStoppable }
        if count != stoppableSessionCount { stoppableSessionCount = count }
        sessionsDidChange(immediately: immediately, reorder: reorder)
    }

    private func updateSession(_ summary: SessionSummary) {
        let id = summary.id
        if sessionPositions.count != sessionRows.count, sessionPositions[id] != nil {
            // A snapshot can contain the same ID twice. A delta replaces all its copies.
            var rows = sessionRows.filter { $0.id != id }
            rows.append(summary)
            replaceSessions(rows.sorted { $0.updatedMs > $1.updatedMs })
            return
        }

        if let index = sessionPositions[id] {
            let before = sessionRows[index]
            guard before != summary else { return }
            let movesEarlier = index > 0 && sessionRows[index - 1].updatedMs < summary.updatedMs
            let movesLater = index + 1 < sessionRows.count && sessionRows[index + 1].updatedMs >= summary.updatedMs
            if before.updatedMs == summary.updatedMs || (!movesEarlier && !movesLater) {
                sessionRows[index] = summary
            } else {
                sessionRows.remove(at: index)
                let destination = insertionIndex(for: summary.updatedMs)
                sessionRows.insert(summary, at: destination)
                indexSessions(in: min(index, destination)...max(index, destination))
            }
            sessionSlots[id]?.summary = summary
            if Self.navigationChanged(from: before, to: summary) { navigationRevision &+= 1 }
            if before.isStoppable != summary.isStoppable { stoppableSessionCount += summary.isStoppable ? 1 : -1 }
            let structural = before.status != summary.status || before.shared != summary.shared
                || before.helperOf != summary.helperOf || before.project != summary.project
                || before.createdMs != summary.createdMs
            sessionsDidChange(immediately: structural,
                              reorder: structural || before.spokeOrUpdatedMs != summary.spokeOrUpdatedMs)
        } else {
            let index = insertionIndex(for: summary.updatedMs)
            sessionRows.insert(summary, at: index)
            indexSessions(in: index...(sessionRows.count - 1))
            sessionSlots[id] = SummarySlot(summary)
            sessionMembership &+= 1
            navigationRevision &+= 1
            if summary.isStoppable { stoppableSessionCount += 1 }
            sessionsDidChange(immediately: true)
        }
    }

    private static func navigationChanged(from before: SessionSummary, to after: SessionSummary) -> Bool {
        before.cwd != after.cwd || before.createdMs != after.createdMs || before.helperOf != after.helperOf
            || before.askedBy != after.askedBy
    }

    /// The stable timestamp sort places a moved or inserted row after existing ties.
    private func insertionIndex(for updatedMs: Int64) -> Int {
        var lower = 0
        var upper = sessionRows.count
        while lower < upper {
            let mid = lower + (upper - lower) / 2
            if sessionRows[mid].updatedMs >= updatedMs {
                lower = mid + 1
            } else {
                upper = mid
            }
        }
        return lower
    }

    private func indexSessions(in range: ClosedRange<Int>) {
        for i in range {
            sessionPositions[sessionRows[i].id] = i
        }
    }

    private func removeSession(_ id: String) {
        guard sessionPositions[id] != nil else { return }
        replaceSessions(sessionRows.filter { $0.id != id })
    }

    /// Whether this machine has (or had, while this app ran) the session.
    func knows(_ id: String) -> Bool { session(id) != nil || timelines[id] != nil }

    /// Live Activity tokens, kept so they're sent again after reconnecting.
    @ObservationIgnored private var activityTokens: [String: String?] = [:]

    func registerActivityToken(kind: String, token: String?) {
        if activityTokens[kind] == .some(token) { return }
        activityTokens[kind] = .some(token)
        if state == .connected { send(.registerActivityToken(kind: kind, token: token)) }
    }

    /// Which notifications this phone wants. The Mac keeps it (pushes come from
    /// there, also while the app is closed); sent again on every connect.
    var notify: Bool {
        get { UserDefaults.standard.object(forKey: "notify") as? Bool ?? true }
        set { UserDefaults.standard.set(newValue, forKey: "notify"); sendNotificationSettings() }
    }

    /// Also when a turn finishes or a session is shared (approvals and errors always).
    var notifyFinished: Bool {
        get { UserDefaults.standard.object(forKey: "notifyFinished") as? Bool ?? true }
        set { UserDefaults.standard.set(newValue, forKey: "notifyFinished"); sendNotificationSettings() }
    }

    /// "Notify when checks finish": "lead" (runs in a Lead or a session it
    /// started), "all" or "off". The Mac treats a phone that never said as "lead".
    var notifyChecks: String {
        get { UserDefaults.standard.string(forKey: "notifyChecks") ?? "lead" }
        set {
            UserDefaults.standard.set(newValue, forKey: "notifyChecks")
            // One choice for the phone: every connected Mac hears it now.
            for connection in machines?.all ?? [self] { connection.sendNotificationSettings() }
        }
    }

    var reminderMinutes: Int {
        get { UserDefaults.standard.object(forKey: "approvalReminderMinutes") as? Int ?? 3 }
        set { UserDefaults.standard.set(newValue, forKey: "approvalReminderMinutes"); sendNotificationSettings() }
    }

    private func sendNotificationSettings() {
        if state == .connected { send(.setNotifications(on: notify, finished: notifyFinished, reminderMinutes: reminderMinutes,
                                                             checks: UserDefaults.standard.string(forKey: "notifyChecks"))) }
    }

    /// Ask the Mac to keep these levels, now or once it's connected again.
    func setPushLevels(_ plan: PushPlan) {
        guard pushPlan != nil else { return }
        unconfirmedPushPlan = plan
        sendUnconfirmedPushPlan()
    }

    private func sendUnconfirmedPushPlan() {
        guard state == .connected, let plan = unconfirmedPushPlan else { return }
        send(.setPushLevels(levels: plan.levels, times: plan.times))
    }

    /// Hold ordinary finished turns for `minutes`, then get one push (0: end it now).
    func bundleFinishes(minutes: Int) {
        guard state == .connected, pushPlan != nil else { return }
        send(.bundleFinishes(minutes: minutes))
    }

    private func registerPush() {
        guard let pushToken else { return }
        let env = Bundle.main.object(forInfoDictionaryKey: "StyrmanAPNsEnvironment") as? String ?? "sandbox"
        send(.registerPush(token: pushToken, env: env == "production" ? "production" : "sandbox"))
    }

    /// Stop sharing a session with the phones (the session keeps running).
    /// Switch a session's permission mode (Claude in `styr claude`). The Mac presses
    /// Shift+Tab until its footer shows it; the session's `mode` follows. If it
    /// hasn't after a few seconds, say so (that version of Claude may not have it).
    func setMode(_ session: String, to mode: PermissionMode) {
        guard state == .connected else { return }
        send(.setMode(session: session, mode: mode.rawValue))
        Task { [weak self] in
            try? await Task.sleep(for: .seconds(6))
            guard let self, let s = self.session(session),
                  s.mode != mode.rawValue, self.lastError == nil else { return }
            self.lastError = "Claude didn't switch to \(mode.label). This version may not have that mode, or a dialog is open in its terminal."
        }
    }

    /// Ask what this session's agent can be switched to (arrives in `models`).
    func getModels(_ session: String) {
        guard state == .connected else { return }
        send(.getModels(session: session))
    }

    /// Restart the agent with another model and/or effort, resuming the conversation.
    func setModel(_ session: String, model: String?, effort: String?) {
        guard state == .connected else { lastError = "Not connected to your Mac."; return }
        send(.setModel(session: session, model: model, effort: effort))
    }

    /// Ask for the session folder's uncommitted changes (they arrive in `changes`).
    func getChanges(_ session: String, review: Bool = false, markReviewed: String? = nil) {
        #if DEBUG
        if isFixture { return }
        #endif
        guard state == .connected else { return }
        let includeReview = review || markReviewed != nil || changes[session]?.review != nil
        // Keep the current review data while refreshing so another view's
        // request can still opt in while this one is in flight.
        if changes[session]?.review == nil { changes[session] = nil }
        send(.getChanges(session: session, review: includeReview, markReviewed: markReviewed))
    }

    func getCheckpoints(_ session: String) {
        #if DEBUG
        if isFixture { return }
        #endif
        guard state == .connected, checkpointsSupported else { return }
        send(.getCheckpoints(session: session))
    }

    func previewRevert(_ session: String, seq: UInt64) {
        #if DEBUG
        if isFixture { return }
        #endif
        guard state == .connected, checkpointsSupported else { return }
        revertPreview[session] = nil
        send(.previewRevert(session: session, seq: seq))
    }

    func revertTurn(_ session: String, seq: UInt64, review: Bool = false) {
        guard state == .connected, checkpointsSupported else {
            lastError = "Not connected to your Mac."
            return
        }
        reverting.insert(session)
        send(.revertTurn(session: session, seq: seq, review: review || changes[session]?.review != nil))
    }

    /// Commit everything in the session's folder (skipped if `message` is empty), then
    /// push if asked. Fresh changes follow.
    func commit(_ session: String, message: String, push: Bool, review: Bool = false) {
        guard state == .connected else { lastError = "Not connected to your Mac."; return }
        committing.insert(session)
        commitResult[session] = nil
        send(.commit(session: session, message: message, push: push, review: review || changes[session]?.review != nil))
    }

    /// Ask for a session's terminal screen for the next 20 s (call again to keep it).
    func watchScreen(_ session: String) {
        guard state == .connected else { return }
        send(.watchScreen(session: session))
    }

    /// Restart a session whose wrapper is older than the Mac's Styrman: the same
    /// conversation, resumed in a new wrapper with the live terminal.
    func reopenSession(_ session: String) {
        guard state == .connected else { lastError = "Not connected to your Mac."; return }
        send(.reopenSession(session: session))
    }

    private func reconcileMovedPrompts(_ summary: SessionSummary) {
        guard let ids = summary.longSession?.movedPromptIDs, !ids.isEmpty,
              let timeline = timelines[summary.id], !timeline.pending.isEmpty else { return }
        for id in ids { timeline.dropPending("", promptId: id) }
        saveOutbox()
        releaseSubscriptionIfIdle(summary.id)
    }

    func freshSession(_ session: String) {
        guard state == .connected else { lastError = "Not connected to your Mac."; return }
        send(.freshSession(session: session))
    }

    func getAutoFreshDefault() {
        guard state == .connected else { return }
        send(.getAutoFreshDefault)
    }

    /// Asks the Mac; the switch shows the value it confirms, not the tap.
    func setLeadAnswers(_ on: Bool) {
        guard state == .connected, leadAnswersCanEdit else { return }
        send(.setLeadAnswers(enabled: on))
    }

    /// Take back the Lead's answer before the helper gets it: the question is yours again.
    func undoLeadAnswer(_ session: String, id: String) {
        guard state == .connected else { lastError = "Not connected to your Mac."; return }
        send(.undoLeadAnswer(session: session, id: id))
    }

    /// Asks the Mac; the switch shows the value it confirms, not the tap.
    func setAutoFreshDefault(_ on: Bool) {
        guard state == .connected, autoFreshCanEdit else { return }
        send(.setAutoFreshDefault(enabled: on))
    }

    /// Turn automatic handoff on or off for one session.
    func setAutoFresh(_ session: String, enabled: Bool) {
        guard state == .connected else { lastError = "Not connected to your Mac."; return }
        send(.setAutoFresh(session: session, enabled: enabled, stateFolder: nil))
    }

    func dismissLongSession(_ session: String) {
        guard state == .connected else { lastError = "Not connected to your Mac."; return }
        send(.dismissLongSession(session: session))
    }

    func confirmFresh(_ session: String, replacement: String) {
        guard state == .connected else { lastError = "Not connected to your Mac."; return }
        send(.confirmFresh(session: session, replacement: replacement))
    }

    func decideCache(_ session: String, offer: String, fresh: Bool) {
        guard state == .connected else { lastError = "Not connected to your Mac."; return }
        send(.decideCache(session: session, offer: offer, fresh: fresh))
    }

    /// Continue `session`'s work with `to` in its folder; the new session opens.
    func handoff(_ session: String, to: AgentKind?) {
        guard state == .connected else { lastError = "Not connected to your Mac."; return }
        send(.handoff(session: session, to: to))
    }

    // MARK: Terminals of your own

    var lastTerminalFolder: String? {
        get { TerminalShortcut.defaults.string(forKey: "terminal.folder." + (credentials?.deviceId ?? host)) }
        set {
            TerminalShortcut.defaults.set(newValue, forKey: "terminal.folder." + (credentials?.deviceId ?? host))
            if let id = credentials?.deviceId { TerminalShortcut.defaults.set(id, forKey: "terminal.lastMachine") }
        }
    }

    func reuseExclusions(forceNew: Bool, excluding: Set<String>) -> [String]? {
        TerminalShortcut.reuseExcept(forceNew: forceNew, openTabs: excluding,
                                     attached: Set(shellSinks.keys).union(closedShells.keys))
    }

    /// Open a terminal of your own: in `session`'s folder, else `cwd`, else home.
    /// `openedShell` (or `shellError`) answers.
    func openShell(session: String? = nil, cwd: String? = nil, cols: Int = 0, rows: Int = 0, reuseExcept: [String]? = nil) {
        guard !openingShell else { return }
        openedShell = nil
        shellError = nil
        guard state == .connected else { shellError = "Not connected to \(host)."; return }
        guard shellSupported else {
            shellError = "Only the owner can open a terminal on \(host)."
            return
        }
        openingShell = true
        send(.openShell(session: session, cwd: cwd, cols: cols, rows: rows, reuseExcept: reuseExcept), failed: { [weak self] in
            self?.openingShell = false
            self?.shellError = "Couldn't reach \(self?.host ?? "the machine")."
        })
    }

    /// Draw a terminal's frames (nil: stop). Attaching asks for a whole screen.
    func setShellSink(_ id: String, _ sink: ((_ data: Data, _ full: Bool) -> Void)?) {
        shellSinks[id] = sink
        if sink != nil, state == .connected { send(.attachShell(shell: id)) }
    }

    func shellInput(_ id: String, _ bytes: Data) {
        guard state == .connected, !bytes.isEmpty else { return }
        send(.shellInput(shell: id, data: bytes.base64EncodedString()))
    }

    func shellResize(_ id: String, cols: Int, rows: Int) {
        guard state == .connected, cols > 0, rows > 0 else { return }
        send(.shellResize(shell: id, cols: cols, rows: rows))
    }

    /// Hang up the terminal's shell and what runs in it.
    func closeShell(_ id: String) {
        guard state == .connected else { return }
        send(.closeShell(shell: id))
    }

    /// Done with what `openShell` answered (the view showing it took it).
    func takeOpenedShell() {
        openedShell = nil
        shellError = nil
    }

    /// Draw a session's live terminal frames (nil: stop).
    func setTerminalSink(_ session: String, _ sink: ((_ data: Data, _ full: Bool) -> Void)?) {
        terminalSinks[session] = sink
    }

    /// Typed in the live terminal: straight to the agent's terminal.
    func terminalInput(_ session: String, _ bytes: Data) {
        guard state == .connected, !bytes.isEmpty else { return }
        send(.terminalInput(session: session, data: bytes.base64EncodedString()))
    }

    /// Size the agent's terminal to the live terminal view; 0×0 gives it back to the Mac.
    func terminalResize(_ session: String, cols: Int, rows: Int) {
        guard state == .connected else { return }
        send(.terminalResize(session: session, cols: cols, rows: rows))
    }

    /// Press keys in the agent's terminal, to answer what the app can't show as a card.
    func pressKeys(_ session: String, _ keys: [String]) {
        guard state == .connected else { return }
        send(.pressKeys(session: session, keys: keys))
        // The screen follows, a moment later.
        Task { try? await Task.sleep(for: .milliseconds(400)); watchScreen(session) }
    }

    /// Stop the agent's current turn (Esc in its terminal).
    func interrupt(_ session: String) {
        guard state == .connected else { return }
        send(.interrupt(session: session))
    }

    /// Quit the agent on the Mac (closing the tab if the phone opened it) and drop it
    /// from the list.
    func endSession(_ session: String) {
        guard state == .connected else { return }
        removeSession(session)
        send(.endSession(session: session))
    }

    /// Name a session (empty: its own title again); its cmux tab takes it too.
    func rename(_ session: String, to name: String) {
        guard state == .connected else { return }
        let name = name.split(whereSeparator: \.isWhitespace).joined(separator: " ")
        if var summary = self.session(session) {
            summary.name = name.isEmpty ? nil : name
            updateSession(summary)
        }
        send(.rename(session: session, name: name))
    }

    func stopSharing(_ session: String) {
        guard state == .connected else { return }
        removeSession(session)
        send(.stopSharing(session: session))
    }

    /// Make a folder inside `parent`; the picker then shows (and can select) it.
    func editProjects(_ message: ClientMsg) {
        guard state == .connected, projectsSupported else { return }
        send(message) { [weak self] in self?.projectError = "The project change didn't reach the Mac. Try again." }
    }

    func createFolder(in parent: String, named name: String) {
        guard state == .connected else { return }
        send(.createFolder(parent: parent, name: name))
    }

    func listFolders(_ path: String? = nil) {
        guard state == .connected else { return }
        send(.listFolders(path: path))
    }

    /// Start `agent` in `cwd` in a new cmux tab on the Mac.
    /// `compare`: also start that agent in `cwd` with the same first message, both in
    /// one goal brief. `goal`: make the first message the new session's goal brief.
    /// Both need a first message (a daemon from before them starts just the one).
    func startSession(agent: AgentKind, cwd: String, prompt: String?,
                      compare: AgentKind? = nil, goal: Bool = false, worktree: Bool = false,
                      size: TaskSize? = nil) -> Bool {
        guard state == .connected, !worktree || sessionBranchesSupported else { return false }
        let p = prompt?.trimmingCharacters(in: .whitespacesAndNewlines)
        startPrompt = (p?.isEmpty ?? true) ? nil : p
        send(.startSession(agent: agent, cwd: cwd, prompt: startPrompt,
                           compare: startPrompt == nil ? nil : compare,
                           goal: startPrompt != nil && goal, worktree: worktree, size: size))
        return true
    }

    func startLead(name: String?, replace: Bool = false, replaces: String? = nil) {
        guard state == .connected else {
            startLeadError = "Not connected to your Mac."
            return
        }
        send(.startLead(name: name, replace: replace, replaces: replaces)) { [weak self] in
            self?.startLeadError = "The Lead request didn't reach the Mac. Try again."
        }
    }

    /// Advisory only. A lost or slow preview falls through to the ordinary start.
    func checkoutPeers(beforeStartingIn cwd: String) async -> [CheckoutPeer] {
        guard state == .connected, checkoutPeersSupported else { return [] }
        let id = UUID().uuidString
        let (replies, reply) = AsyncStream<[CheckoutPeer]>.makeStream()
        checkoutRequests[id] = reply
        send(.getCheckoutPeers(id: id, cwd: cwd))
        let timeout = Task {
            try? await Task.sleep(for: .seconds(1))
            reply.finish()
        }
        defer {
            timeout.cancel()
            checkoutRequests.removeValue(forKey: id)
        }
        var iterator = replies.makeAsyncIterator()
        return await iterator.next() ?? []
    }

    /// Send a prompt; it shows as pending until the agent picks it up.
    @discardableResult
    /// Transfer over the currently connected route, including the pinned LAN fallback.
    func resumeHTTP(_ components: [String], method: String = "GET", body: Data? = nil) async throws -> Data {
        guard state == .connected, resumeSupported, let creds = credentials else {
            throw QuickAnswer.Failure.status(0, "This Mac is not available for continuation.")
        }
        let base = httpBase(creds)
        let url = components.reduce(base.appending(path: "v1/resume")) { $0.appending(component: $1) }
        var request = URLRequest(url: url)
        request.httpMethod = method
        request.httpBody = body
        request.setValue("Bearer \(creds.token)", forHTTPHeaderField: "Authorization")
        if body != nil { request.setValue("application/json", forHTTPHeaderField: "Content-Type") }
        request.timeoutInterval = 110
        let (response, metadata) = try await session.data(for: request)
        let status = (metadata as? HTTPURLResponse)?.statusCode ?? 0
        guard status == 200 else {
            let error = try? JSONDecoder().decode([String: String].self, from: response)
            throw QuickAnswer.Failure.status(status, error?["error"] ?? "The Mac could not complete the request (\(status)).")
        }
        guard response.count <= 7 * 1024 * 1024 else {
            throw QuickAnswer.Failure.status(413, "The checkpoint exceeds the transfer limit.")
        }
        return response
    }

    #if os(iOS)
    /// Preview failures belong to the preview sheet, independent of the live connection.
    func previewHTTP(_ source: URLRequest, target: WebPreviewURL) async throws -> (Data, HTTPURLResponse) {
        guard !isDemo, let creds = credentials else { throw URLError(.userAuthenticationRequired) }
        let request = try target.daemonRequest(for: source, base: httpBase(creds), token: creds.token)
        let (data, response) = try await ephemeralSession.data(for: request, delegate: WebPreviewRedirectDelegate())
        guard let response = response as? HTTPURLResponse else { throw URLError(.badServerResponse) }
        return (data, response)
    }
    #endif

    /// Save an image or file on the Mac for a message; returns its path there.
    func upload(session: String, name: String, data: Data) async throws -> String {
        try await upload(session: session, name: name) { request in
            try await self.session.upload(for: request, from: data)
        }
    }

    func upload(session: String, name: String, file: URL) async throws -> String {
        try await upload(session: session, name: name) { request in
            try await self.session.upload(for: request, fromFile: file)
        }
    }

    private func upload(session: String, name: String,
                        transfer: (URLRequest) async throws -> (Data, URLResponse)) async throws -> String {
        guard let creds = credentials else { throw QuickAnswer.Failure.status(0, "Not paired") }
        // Over the same route as the live connection (Tailscale or the local network).
        let base = httpBase(creds)
        var c = URLComponents(url: base.appending(path: "v1/upload").appending(path: session),
                              resolvingAgainstBaseURL: false)!
        c.queryItems = [URLQueryItem(name: "name", value: name)]
        var req = URLRequest(url: c.url!)
        req.httpMethod = "POST"
        req.setValue("Bearer \(creds.token)", forHTTPHeaderField: "Authorization")
        req.setValue("application/octet-stream", forHTTPHeaderField: "Content-Type")
        req.timeoutInterval = 60
        let (body, resp) = try await transfer(req)
        let status = (resp as? HTTPURLResponse)?.statusCode ?? 0
        let json = try? JSONSerialization.jsonObject(with: body) as? [String: Any]
        guard status == 200, let path = json?["path"] as? String else {
            let why = if status == 413, !Attachment.isVideo(name) {
                "\(name) is too large (25 MB at most)."
            } else {
                json?["error"] as? String ?? (status == 413 ? "\(name) exceeds the Mac's upload limit." : "Upload failed (\(status)).")
            }
            throw QuickAnswer.Failure.status(status, why)
        }
        return path
    }

    /// A call to the Mac's HTTP API with this phone's token (used by Results and Decks).
    func httpCall(_ path: String, query: [URLQueryItem] = [], method: String = "GET",
                  body: Data? = nil, timeout: TimeInterval = 30, ephemeral: Bool = false) async throws -> (Data, Int) {
        let (data, status, _) = try await httpResponse(path, query: query, method: method, body: body,
                                                       timeout: timeout, ephemeral: ephemeral)
        return (data, status)
    }

    /// `httpCall` with the response's headers (lowercased names).
    func httpResponse(_ path: String, query: [URLQueryItem] = [], method: String = "GET",
                      body: Data? = nil, timeout: TimeInterval = 30,
                      ephemeral: Bool = false) async throws -> (Data, Int, [String: String]) {
        if let local {
            let (data, status) = try local.request(path, query: query, method: method, body: body, on: self)
            return (data, status, [:])
        }
        guard let creds = credentials else { throw QuickAnswer.Failure.status(0, "Not paired") }
        let base = httpBase(creds)
        var c = URLComponents(url: base.appending(path: path), resolvingAgainstBaseURL: false)
        if !query.isEmpty { c?.queryItems = query }
        guard let url = c?.url else { throw QuickAnswer.Failure.status(0, "Bad address") }
        var req = URLRequest(url: url)
        req.httpMethod = method
        if ephemeral {
            req.cachePolicy = .reloadIgnoringLocalCacheData
        }
        req.setValue("Bearer \(creds.token)", forHTTPHeaderField: "Authorization")
        if let body {
            req.setValue("application/json", forHTTPHeaderField: "Content-Type")
            req.httpBody = body
        }
        req.timeoutInterval = timeout
        let activeSession = ephemeral ? self.ephemeralSession : self.session
        let (data, resp) = try await activeSession.data(for: req)
        let http = resp as? HTTPURLResponse
        var headers: [String: String] = [:]
        for (k, v) in http?.allHeaderFields ?? [:] {
            if let k = k as? String, let v = v as? String { headers[k.lowercased()] = v }
        }
        return (data, http?.statusCode ?? 0, headers)
    }

    /// A file an agent showed (`styr show`), from the cache or the Mac. Shown files
    /// never change, so a copy kept once is good for good.
    func sharedFile(session: String, file: String) async throws -> Data {
        let cached = Self.sharedFileCache(session: session, file: file)
        if let cached, let data = try? Data(contentsOf: cached) { return data }
        guard let creds = credentials else { throw QuickAnswer.Failure.status(0, "Not paired") }
        let base = httpBase(creds)
        var req = URLRequest(url: base.appending(path: "v1/file").appending(path: session).appending(path: file))
        req.setValue("Bearer \(creds.token)", forHTTPHeaderField: "Authorization")
        req.timeoutInterval = 60
        let (body, resp) = try await self.session.data(for: req)
        let status = (resp as? HTTPURLResponse)?.statusCode ?? 0
        guard status == 200 else {
            throw QuickAnswer.Failure.status(status, status == 404 ? "The Mac no longer has this file." : "Couldn't load it (\(status)).")
        }
        if let cached {
            try? FileManager.default.createDirectory(at: cached.deletingLastPathComponent(), withIntermediateDirectories: true)
            try? body.write(to: cached, options: .atomic)
        }
        return body
    }

    /// A PDF or image a session's reply names, fetched from the Mac (only files in the
    /// session's folder) into a temporary file under its own name, for Quick Look.
    func mentionedFile(session: String, path: String) async throws -> URL {
        guard let creds = credentials, state == .connected else {
            throw QuickAnswer.Failure.status(0, "Your Mac isn't connected.")
        }
        let base = httpBase(creds)
        var c = URLComponents(url: base.appending(path: "v1/mentioned").appending(path: session),
                              resolvingAgainstBaseURL: false)
        c?.queryItems = [URLQueryItem(name: "path", value: path)]
        guard let url = c?.url else { throw URLError(.badURL) }
        var req = URLRequest(url: url)
        req.setValue("Bearer \(creds.token)", forHTTPHeaderField: "Authorization")
        req.timeoutInterval = 60
        let (body, resp) = try await self.session.data(for: req)
        let status = (resp as? HTTPURLResponse)?.statusCode ?? 0
        guard status == 200 else {
            let message = (try? JSONDecoder().decode([String: String].self, from: body))?["error"]
            throw QuickAnswer.Failure.status(status, message.map { "\($0)." } ?? "Couldn't load it (\(status)).")
        }
        let name = (resp as? HTTPURLResponse)?.suggestedFilename ?? (path as NSString).lastPathComponent
        let safe = (name as NSString).lastPathComponent
        let dir = FileManager.default.temporaryDirectory.appending(path: "mentioned").appending(path: UUID().uuidString)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        let file = dir.appending(path: safe.isEmpty || safe == ".." ? "file" : safe)
        try body.write(to: file)
        return file
    }

    /// Where a shown file is kept on the phone (Caches: iOS may clear it; it's fetched again).
    nonisolated static func sharedFileCache(session: String, file: String) -> URL? {
        let safe = { (s: String) in s.filter { $0.isLetter || $0.isNumber || "._-".contains($0) } }
        guard !safe(file).isEmpty,
              let dir = FileManager.default.urls(for: .cachesDirectory, in: .userDomainMask).first else { return nil }
        return dir.appending(path: "shown").appending(path: safe(session)).appending(path: safe(file))
    }

    /// Send a message to a session. While the Mac isn't connected it waits on the
    /// phone and goes once it is.
    func sendPrompt(session: String, text: String) -> Bool {
        sendTrackedPrompt(session: session, text: text) != nil
    }

    /// Return the local prompt ID so the sender can follow its outbox state.
    func sendTrackedPrompt(session: String, text: String) -> UUID? {
        let text = text.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !text.isEmpty else { return nil }
        let tl = timeline(for: session)
        guard state == .connected, tl.isLive else {
            let id = tl.addPending(text, outbox: true)
            saveOutbox()
            if state == .connected { subscribe(session) }
            return id
        }
        let id = tl.addPending(text)
        saveOutbox()
        if let p = tl.pending.first(where: { $0.id == id }) { transmit(session: session, tl, p) }
        return id
    }

    func typePromptNow(session: String, id: UUID, confirmedMenu: Bool) {
        guard state == .connected, typeNowSupported, self.session(session)?.canTypeNow == true,
              let timeline = existingTimeline(for: session), timeline.isLive,
              timeline.pending.contains(where: { $0.id == id && $0.canRecall && !$0.recalling })
        else { return }
        send(.typePromptNow(session: session, id: id.uuidString, confirmedMenu: confirmedMenu))
    }

    func recallPrompt(session: String, _ id: UUID, editorID: UUID) {
        guard state == .connected, promptRecallSupported, let tl = existingTimeline(for: session),
              tl.isLive, let prompt = tl.beginRecall(id) else { return }
        let key = RecallKey(session: session, id: id)
        pendingRecalls[key] = Unsent(session: session, id: id, text: prompt.text, unconfirmed: false, failed: nil,
                                     recallEditor: editorID)
        guard saveOutbox(), outboxDefaults.synchronize() else {
            pendingRecalls.removeValue(forKey: key)
            saveOutbox()
            tl.finishRecall(id: prompt.wireId, recalled: false, reason: "Couldn't save the recall. Try again.")
            return
        }
        transmitRecall(key)
    }

    private func transmitRecall(_ key: RecallKey) {
        guard state == .connected, promptRecallSupported, pendingRecalls[key] != nil else { return }
        recallRetries[key]?.cancel()
        recallRetries[key] = Task { @MainActor [weak self] in
            do { try await Task.sleep(for: .seconds(15)) } catch { return }
            self?.transmitRecall(key)
        }
        send(.recallPrompt(session: key.session, id: key.id.uuidString))
    }

    /// Once the subscription has caught up, send prompts still in the outbox.
    func resendPendingPrompts(session: String) {
        guard let tl = existingTimeline(for: session), tl.isLive, tl.hasResendable else { return }
        // A prompt already taken by the agent may be in the missing prefix.
        let reconciling = tl.pending.contains(where: \.unconfirmed) && requestEarlierHistory(session)
        let prompts = tl.takeResendable(includeUnconfirmed: !reconciling)
        guard !prompts.isEmpty else { return }
        saveOutbox()
        for prompt in prompts { transmit(session: session, tl, prompt) }
    }

    /// Send a pending prompt with its id; unconfirmed if the Mac doesn't answer.
    private func transmit(session: String, _ tl: SessionTimeline, _ p: SessionTimeline.PendingPrompt) {
        let id = p.id
        let socket = task
        send(.sendPrompt(session: session, text: p.text, id: p.wireId)) { [weak self, weak socket] in
            guard let self, self.task === socket else { return }
            tl.markUnconfirmed(id)
            self.saveOutbox()
        }
        Task { @MainActor [weak tl, weak self, weak socket] in
            try? await Task.sleep(for: .seconds(15))
            guard let self, self.task === socket else { return }
            tl?.markUnconfirmed(id)
            self.saveOutbox()
        }
    }

    /// Whether the Mac reads aloud (`styr voice setup`), and its voices. Asking
    /// also wakes its voice, so the next reply starts without a wait.
    func speechStatus() async throws -> MacVoice.Status {
        guard let creds = credentials else { throw QuickAnswer.Failure.status(0, "Not paired") }
        let base = httpBase(creds)
        var req = URLRequest(url: base.appending(path: "v1/speech"))
        req.setValue("Bearer \(creds.token)", forHTTPHeaderField: "Authorization")
        req.timeoutInterval = 10
        let (body, resp) = try await self.session.data(for: req)
        let status = (resp as? HTTPURLResponse)?.statusCode ?? 0
        // An older styrd has no voice: the same as not set up.
        guard status == 200 else { return MacVoice.Status(ready: false, voices: []) }
        return try JSONDecoder().decode(MacVoice.Status.self, from: body)
    }

    /// `text` read by the Mac in `voice`, as WAV audio.
    func speech(_ text: String, voice: String, timeout: TimeInterval) async throws -> Data {
        guard let creds = credentials, state == .connected else { throw QuickAnswer.Failure.status(0, "The Mac isn't connected.") }
        let base = httpBase(creds)
        var req = URLRequest(url: base.appending(path: "v1/speech"))
        req.httpMethod = "POST"
        req.setValue("Bearer \(creds.token)", forHTTPHeaderField: "Authorization")
        req.setValue("application/json", forHTTPHeaderField: "Content-Type")
        req.timeoutInterval = timeout
        req.httpBody = try JSONSerialization.data(withJSONObject: ["text": text, "voice": voice])
        let (body, resp) = try await self.session.data(for: req)
        let status = (resp as? HTTPURLResponse)?.statusCode ?? 0
        guard status == 200 else {
            let json = try? JSONSerialization.jsonObject(with: body) as? [String: Any]
            throw QuickAnswer.Failure.status(status, json?["error"] as? String ?? "The Mac couldn't read it (\(status)).")
        }
        return body
    }

    /// Crash and hang reports iOS gave the app: to the Mac, then off the phone.
    func sendDiagnostics() {
        guard makeSocket == nil, let creds = credentials else { return }
        let files = Diagnostics.waiting()
        guard !files.isEmpty else { return }
        let base = httpBase(creds)
        let session = self.session
        Task.detached {
            for file in files {
                guard let data = try? Data(contentsOf: file) else { continue }
                var req = URLRequest(url: base.appending(path: "v1/diagnostics"))
                req.httpMethod = "POST"
                req.setValue("Bearer \(creds.token)", forHTTPHeaderField: "Authorization")
                req.setValue("application/json", forHTTPHeaderField: "Content-Type")
                req.timeoutInterval = 30
                guard let (_, resp) = try? await session.upload(for: req, from: data),
                      (resp as? HTTPURLResponse)?.statusCode == 200 else { return }
                try? FileManager.default.removeItem(at: file)
            }
        }
    }

    /// Send a message that failed or went unconfirmed once more.
    @discardableResult
    func retryPrompt(session: String, _ id: UUID) -> Bool {
        let tl = timeline(for: session)
        guard state == .connected, tl.isLive else { return false }
        if let batch = tl.promptReviewBatch(for: id) {
            send(.reviewPrompt(session: session, batch: batch, retry: true))
            return true
        }
        guard let p = tl.prepareRetry(id) else { return false }
        saveOutbox()
        transmit(session: session, tl, p)
        return true
    }

    private struct PermissionAnswerKey: Hashable {
        let session: String
        let request: String
    }

    private struct PermissionAnswer {
        let id = UUID()
        let failed: @MainActor () -> Void
    }

    @ObservationIgnored private var permissionAnswers: [PermissionAnswerKey: PermissionAnswer] = [:]

    func isSendingPermissionAnswer(session: String, request: String) -> Bool {
        permissionAnswers[PermissionAnswerKey(session: session, request: request)] != nil
    }

    /// Let go of an answer that never got a reply, so the request can be answered again.
    func abandonPermissionAnswer(session: String, request: String) {
        permissionAnswers.removeValue(forKey: PermissionAnswerKey(session: session, request: request))
    }

    /// The card closes when the daemon's permission_resolved event arrives.
    @discardableResult
    /// `alwaysPicked`: "Always for this repo" is on. The Mac keeps the answer (or
    /// makes the approval's rule) once it has accepted it, in the same command;
    /// for a question, these are the questions answered by picking, not typing.
    func resolvePermission(session: String, request: String, option: String,
                           alwaysPicked: [String]? = nil,
                           failed: @escaping @MainActor () -> Void = {}) -> Bool {
        guard state == .connected, task != nil || isDemo else {
            lastError = "Your answer wasn't sent. Reconnect to your Mac and try again."
            return false
        }
        let key = PermissionAnswerKey(session: session, request: request)
        let answer = PermissionAnswer(failed: failed)
        if task != nil { permissionAnswers[key] = answer }
        let message: ClientMsg = if let alwaysPicked, savedAnswersSupported {
            .answerAlways(session: session, request: request, option: option, picked: alwaysPicked)
        } else {
            .resolvePermission(session: session, request: request, option: option)
        }
        send(message) { [weak self] in
            guard let self else { return }
            if !self.isDemo {
                guard self.permissionAnswers[key]?.id == answer.id else { return }
                self.permissionAnswers.removeValue(forKey: key)
            }
            self.lastError = "Your answer didn't reach the Mac. Try again, or answer in the terminal."
            failed()
        }
        return true
    }

    // MARK: Team mode

    /// Replace this device's bearer token after reauthentication and reconnect.
    func replaceCredentials(_ updated: Credentials) throws {
        try CredentialStore.change { $0.update(updated) }
        disconnect()
        credentials = updated
        host = updated.host
        needsReauth = false
        state = .connecting
        connect()
    }

    /// Probe team-mode endpoints (`GET /v1/people` and `GET /v1/admin/requests`).
    /// Quietly marks `teamModeSupported = false` on 404 (personal mode) and sets
    /// `needsReauth = true` when the daemon requires a fresh sign-in.
    func refreshTeamState() async {
        #if DEBUG
        if isFixture { return }
        #endif
        guard let creds = credentials else { return }
        do {
            let people = try await TeamAPI.people(creds)
            teamPeople = people
            teamModeSupported = true
            teamModeKnown = true
            needsReauth = false
        } catch let err as TeamAPIError {
            if err.requiresReauth {
                teamModeSupported = true
                teamModeKnown = true
                needsReauth = true
                return
            }
            if err.status == 404 {
                teamModeSupported = false
                teamModeKnown = true
                isTeamOwner = false
                teamPeople = []
                teamWorkspaces = []
                adminRequests = []
                claims = []
                claimCoverage = nil
                return
            }
            if err.status == 403 {
                teamModeSupported = true
                teamModeKnown = true
                teamPeople = []
            }
        } catch {
            return
        }

        if let ws = try? await TeamAPI.workspaces(creds) {
            teamWorkspaces = ws
        }

        do {
            let pending = try await TeamAdminAPI.pendingRequests(creds)
            adminRequests = pending
            isTeamOwner = true
            teamModeSupported = true
            teamModeKnown = true
        } catch let err as TeamAPIError {
            if err.requiresReauth {
                needsReauth = true
            } else if err.status == 403 || err.status == 404 {
                isTeamOwner = false
                adminRequests = []
            }
        } catch {
            // Transient network error: keep previous state.
        }

        if teamModeSupported {
            await refreshClaimCoverageAndClaims()
        }
    }

    /// Longest-path workspace matching `cwd`, when this Mac is in Team mode.
    func workspace(for cwd: String?) -> TeamWorkspace? {
        guard teamModeSupported, let cwd, !cwd.isEmpty else { return nil }
        let norm = cwd.hasSuffix("/") && cwd.count > 1 ? String(cwd.dropLast()) : cwd
        return teamWorkspaces
            .filter { ws in
                let p = ws.path.hasSuffix("/") && ws.path.count > 1 ? String(ws.path.dropLast()) : ws.path
                return norm == p || norm.hasPrefix(p + "/")
            }
            .max(by: { $0.path.count < $1.path.count })
    }

    /// Whether this device's linked person is an owner or an approver of `cwd`'s workspace.
    func canManageWorkspaceRules(for cwd: String?) -> Bool {
        guard teamModeSupported, let ws = workspace(for: cwd) else { return false }
        if isTeamOwner { return true }
        guard let myDeviceId = credentials?.deviceId,
              let me = teamPeople.first(where: { p in p.devices.contains { $0.id == myDeviceId } }) else {
            return false
        }
        return ws.people.contains { $0.id == me.id && $0.approver }
    }

    /// True when a workspace rule requires an approver/owner and the current user isn't one.
    func isApproverOnlyForCurrentUser(tool: ToolInfo, cwd: String?) -> Bool {
        if tool.isGoalReserveApproval {
            return teamModeSupported && !isTeamOwner
        }
        guard teamModeSupported, let ws = workspace(for: cwd) else { return false }
        let cmd = ["command", "CommandLine", "Command"].compactMap { tool.input[$0]?.string }.first
        guard let matched = WorkspaceRuleHelper.matchingRule(
            in: ws.rules,
            toolKind: tool.kind.rawValue,
            toolName: tool.name,
            command: cmd
        ) else { return false }
        return matched.level == .approver && !canManageWorkspaceRules(for: cwd)
    }

    func submitAdminRequest(_ change: AdminChange) async throws -> AdminRequest {
        #if DEBUG
        if isFixture {
            let req = AdminRequest(
                id: "req-fixture-\(UUID().uuidString.prefix(6))",
                change: change,
                status: .pending,
                requestedBy: "You",
                requestedDevice: credentials?.host ?? "iPhone",
                createdMs: Int64(Date().timeIntervalSince1970 * 1000),
                decidedBy: nil,
                decidedMs: nil
            )
            adminRequests.insert(req, at: 0)
            return req
        }
        #endif
        guard let creds = credentials else { throw PairingError.unreachable("Not paired.") }
        do {
            let req = try await TeamAPI.submitAdmin(creds, change: change)
            if req.status == .pending {
                adminRequests.removeAll { $0.id == req.id }
                adminRequests.insert(req, at: 0)
            }
            return req
        } catch let err as TeamAPIError {
            if err.requiresReauth { needsReauth = true }
            throw err
        }
    }

    func decideAdminRequest(_ id: String, decision: AdminDecision) async throws -> AdminRequest {
        #if DEBUG
        if isFixture {
            if let i = adminRequests.firstIndex(where: { $0.id == id }) {
                let old = adminRequests.remove(at: i)
                return AdminRequest(
                    id: old.id,
                    change: old.change,
                    status: decision == .approve ? .approved : .denied,
                    requestedBy: old.requestedBy,
                    requestedDevice: old.requestedDevice,
                    createdMs: old.createdMs,
                    decidedBy: "You",
                    decidedMs: Int64(Date().timeIntervalSince1970 * 1000)
                )
            }
            throw TeamAPIError(status: 404, serverMessage: "Request not found")
        }
        #endif
        guard let creds = credentials else { throw PairingError.unreachable("Not paired.") }
        do {
            let resolved = try await TeamAdminAPI.decide(creds, id: id, decision: decision)
            adminRequests.removeAll { $0.id == id }
            if decision == .approve {
                Task { [weak self] in await self?.refreshTeamState() }
            Task { [weak self] in await self?.refreshDecks() }
            }
            return resolved
        } catch let err as TeamAPIError {
            if err.requiresReauth { needsReauth = true }
            if err.status == 404 {
                adminRequests.removeAll { $0.id == id }
            }
            throw err
        }
    }

    #if DEBUG
    @ObservationIgnored private(set) var isFixture = false

    /// Offline connection seeded with fixture data (no socket, no Keychain, no outbox I/O).
    init(fixtureCredentials: Credentials) {
        makeSocket = nil
        eventCache = .shared
        recallDrafts = ComposerDrafts(defaults: nil)
        let cfg = URLSessionConfiguration.ephemeral
        cfg.urlCache = nil
        cfg.requestCachePolicy = .reloadIgnoringLocalCacheData
        self.session = URLSession(configuration: cfg, delegate: pinner, delegateQueue: nil)
        self.ephemeralSession = URLSession(configuration: cfg, delegate: pinner, delegateQueue: nil)
        self.credentials = fixtureCredentials
        self.host = fixtureCredentials.host
        self.state = .connected
        self.route = .tailscale
        self.sessionsLoaded = true
        self.isFixture = true
    }

    /// Snapshots: terminals of your own open on this machine (nil: may not open one).
    func applyShellFixture(_ shells: [ShellInfo]?) {
        shellSupported = shells != nil
        self.shells = shells ?? []
    }

    func applyFixture(
        state: State = .connected,
        sessions: [SessionSummary] = [],
        sessionsLoaded: Bool = true,
        timelines: [String: [Event]] = [:],
        briefs: [String: Brief] = [:],
        digest: Digest? = nil,
        changes: [String: (branch: String?, files: [FileDiff], truncated: Bool, ahead: Int?)] = [:],
        checkpoints: [String: [CheckpointInfo]] = [:],
        revertPreview: [String: RevertPreviewInfo] = [:],
        usage: [UsageProvider]? = nil,
        rules: [Rule] = [],
        notes: [Note] = [],
        tasks: [PipelineTask] = [],
        teamModeSupported: Bool = false,
        isTeamOwner: Bool = false,
        needsReauth: Bool = false,
        teamPeople: [TeamPerson] = [],
        teamWorkspaces: [TeamWorkspace] = [],
        adminRequests: [AdminRequest] = [],
        decks: [DeckSummary] = [],
        claims: [InboxClaim] = []
    ) {
        self.state = state
        self.sessionsLoaded = sessionsLoaded
        // Let projection tests inspect seeded rows before Machines starts preloading.
        replaceSessions(sessions, immediately: false)
        self.briefs = briefs
        self.digest = digest
        self.changes = changes.mapValues { ($0.branch, $0.files, $0.truncated, $0.ahead, nil) }
        self.checkpoints = checkpoints
        self.revertPreview = revertPreview
        self.usage = usage
        self.usageSupported = usage != nil
        self.rules = rules
        self.rulesLoaded = true
        self.notes = notes
        self.notesLoaded = true
        self.tasks = tasks
        self.tasksLoaded = true
        self.teamModeSupported = teamModeSupported
        self.teamModeKnown = true
        self.isTeamOwner = isTeamOwner
        self.needsReauth = needsReauth
        self.teamPeople = teamPeople
        self.teamWorkspaces = teamWorkspaces
        self.adminRequests = adminRequests
        self.decks = decks
        self.claims = claims
        for (id, events) in timelines {
            let tl = SessionTimeline(sessionId: id)
            tl.apply(events)
            tl.isLive = true
            self.timelines[id] = tl
        }
    }
    #endif
}

/// Decodes WebSocket frames off the main actor, reusing one decoder in FIFO order.
private actor FrameDecoder {
    private let decoder = JSONDecoder()

    func decode(_ text: String) -> (ServerMsg, Data)? {
        guard let data = text.data(using: .utf8),
              let message = try? decoder.decode(ServerMsg.self, from: data) else { return nil }
        return (message, data)
    }
}

extension LanRoute {
    init?(credentials c: Credentials) {
        self.init(urls: (c.lanURLs ?? []).map(\.absoluteString), cert: c.lanCert)
    }
}

/// Trusts the Mac's self-signed local-network certificate, and only it: a TLS
/// server on one of the route's hosts must present the certificate whose
/// SHA-256 the Mac sent over Tailscale. Other TLS gets the system's checks.
final class LanPinner: NSObject, URLSessionTaskDelegate, @unchecked Sendable {
    private let lock = NSLock()
    private var hosts: Set<String> = []
    private var cert: String?

    func pin(_ route: LanRoute) {
        lock.withLock {
            hosts = Set(route.urls.compactMap { $0.host() })
            cert = route.cert
        }
    }

    /// The hosts whose TLS must present the pinned certificate.
    var pinnedHosts: Set<String> { lock.withLock { hosts } }

    func urlSession(_ session: URLSession, didReceive challenge: URLAuthenticationChallenge,
                    completionHandler: @escaping (URLSession.AuthChallengeDisposition, URLCredential?) -> Void) {
        let (d, c) = decide(challenge)
        completionHandler(d, c)
    }

    func urlSession(_ session: URLSession, task: URLSessionTask, didReceive challenge: URLAuthenticationChallenge,
                    completionHandler: @escaping (URLSession.AuthChallengeDisposition, URLCredential?) -> Void) {
        let (d, c) = decide(challenge)
        completionHandler(d, c)
    }

    private func decide(_ challenge: URLAuthenticationChallenge) -> (URLSession.AuthChallengeDisposition, URLCredential?) {
        let space = challenge.protectionSpace
        guard space.authenticationMethod == NSURLAuthenticationMethodServerTrust,
              let trust = space.serverTrust else { return (.performDefaultHandling, nil) }
        let (hosts, cert) = lock.withLock { (self.hosts, self.cert) }
        guard hosts.contains(space.host) else { return (.performDefaultHandling, nil) }
        guard let cert, let leaf = (SecTrustCopyCertificateChain(trust) as? [SecCertificate])?.first,
              Self.fingerprint(SecCertificateCopyData(leaf) as Data) == cert
        else { return (.cancelAuthenticationChallenge, nil) }
        return (.useCredential, URLCredential(trust: trust))
    }

    static func fingerprint(_ der: Data) -> String {
        SHA256.hash(data: der).map { String(format: "%02x", $0) }.joined()
    }
}

/// What a session's "Hand off when context gets full" row shows: the effective
/// state (the daemon already applies the machine default), whether it can be
/// changed, and the line under it.
struct AutoHandoffState: Equatable {
    var isOn: Bool
    /// Sessions an agent started always hand off; the switch is shown on and disabled.
    var locked: Bool
    /// Only a session in the terminal wrapper can be handed off by the daemon.
    var needsWrapper: Bool
    var note: String
    /// Whether the switch can be changed.
    var canChange: Bool { !locked && !needsWrapper }

    static func make(_ summary: SessionSummary, contextPercent: Double) -> AutoHandoffState {
        let locked = summary.autoFreshLocked
        let needsWrapper = !summary.inTerminalWrapper
        let at = "at \(Int(contextPercent.rounded()))% context"
        let note = needsWrapper ? "Needs the terminal wrapper: start it with styr" : (locked ? "Always on for helpers, \(at)" : at)
        return AutoHandoffState(isOn: locked || summary.autoFresh, locked: locked, needsWrapper: needsWrapper, note: note)
    }
}

extension DaemonConnection {
    func autoHandoff(for summary: SessionSummary) -> AutoHandoffState {
        AutoHandoffState.make(summary, contextPercent: autoFreshContextPercent)
    }
}

struct AppPairingError: LocalizedError, Equatable {
    let errorDescription: String?
    init(_ message: String) { errorDescription = message }
}

/// Why a screen glance didn't give a picture, in words for the alert.
struct ScreenGlanceError: LocalizedError, Equatable {
    let errorDescription: String?
    init(_ message: String) { errorDescription = message }
    static let needsUpdate = ScreenGlanceError("This Mac needs a Styrman update to do this.")
}

// MARK: - Build health

/// Which build this app is, for the Mac's health score per build (`styr builds`).
@MainActor
enum AppBuildInfo {
    static let current: AppBuild = read()

    private static func read() -> AppBuild {
        let info = Bundle.main.infoDictionary
        let commit = (info?["StyrmanCommit"] as? String).flatMap { $0.isEmpty ? nil : $0 }
        // The version number rarely changes; the program's own date tells builds apart.
        let built = Bundle.main.executableURL
            .flatMap { try? $0.resourceValues(forKeys: [.contentModificationDateKey]).contentModificationDate }
            .map { ISO8601DateFormatter().string(from: $0) } ?? ""
        #if targetEnvironment(macCatalyst) || os(macOS)
        let platform = "Mac"
        #else
        let platform = UIDevice.current.model
        #endif
        return AppBuild(version: info?["CFBundleShortVersionString"] as? String ?? "",
                        number: info?["CFBundleVersion"] as? String ?? "",
                        commit: commit,
                        uuids: ownBinaryUUIDs(named: Bundle.main.executableURL?.lastPathComponent ?? "Styrman"),
                        built: built, platform: platform)
    }

    /// The UUIDs of the loaded binaries that are the app's own: the program and,
    /// in a debug build, its debug dylib ("Styrman", "Styrman.debug.dylib").
    /// Crash reports name the same ones, and so do the symbols the Mac keeps.
    nonisolated static func ownBinaryUUIDs(named program: String) -> [String] {
        var found: [String] = []
        for index in 0..<_dyld_image_count() {
            guard let name = _dyld_get_image_name(index), let header = _dyld_get_image_header(index) else { continue }
            let file = (String(cString: name) as NSString).lastPathComponent
            guard file == program || file.hasPrefix(program + ".") else { continue }
            if let uuid = uuid(of: header), !found.contains(uuid) { found.append(uuid) }
        }
        return found.sorted()
    }

    private nonisolated static func uuid(of header: UnsafePointer<mach_header>) -> String? {
        guard header.pointee.magic == MH_MAGIC_64 else { return nil }
        var command = UnsafeRawPointer(header).advanced(by: MemoryLayout<mach_header_64>.size)
        for _ in 0..<header.pointee.ncmds {
            let load = command.loadUnaligned(as: load_command.self)
            if load.cmd == UInt32(LC_UUID) {
                return UUID(uuid: command.loadUnaligned(as: uuid_command.self).uuid).uuidString
            }
            command = command.advanced(by: Int(load.cmdsize))
        }
        return nil
    }
}

/// Notices starts of this build that ended before the app had settled: a mark
/// is set when the app starts connecting and taken away once it is connected,
/// goes to the background, or has run for a while. A mark still there at the
/// next start means that start ended early; the count goes to the Mac with the
/// next `app_health`.
@MainActor
final class LaunchWatch {
    static let shared = LaunchWatch(defaults: .standard)
    private static let launching = "buildHealth.launching"
    private static let failed = "buildHealth.failedLaunches"
    private static let failedBuild = "buildHealth.failedBuild"

    private let defaults: UserDefaults
    private let settleAfter: Duration?
    private var began = false

    /// `settleAfter`: nil never settles by itself (tests).
    init(defaults: UserDefaults, settleAfter: Duration? = .seconds(15)) {
        self.defaults = defaults
        self.settleAfter = settleAfter
    }

    /// Once per start of the app.
    func begin(build: String) {
        guard !began else { return }
        began = true
        if defaults.string(forKey: Self.launching) == build {
            defaults.set(failures(of: build) + 1, forKey: Self.failed)
            defaults.set(build, forKey: Self.failedBuild)
        }
        defaults.set(build, forKey: Self.launching)
        guard let settleAfter else { return }
        Task { [weak self] in
            try? await Task.sleep(for: settleAfter)
            self?.settled()
        }
    }

    /// The app got far enough: this start didn't fail.
    func settled() {
        defaults.removeObject(forKey: Self.launching)
    }

    /// Starts of `build` that ended early and the Mac hasn't heard of.
    func failures(of build: String) -> Int {
        defaults.string(forKey: Self.failedBuild) == build ? defaults.integer(forKey: Self.failed) : 0
    }

    /// The Mac has `count` of them.
    func reported(_ count: Int) {
        let left = defaults.integer(forKey: Self.failed) - count
        if left > 0 {
            defaults.set(left, forKey: Self.failed)
        } else {
            defaults.removeObject(forKey: Self.failed)
            defaults.removeObject(forKey: Self.failedBuild)
        }
    }
}
