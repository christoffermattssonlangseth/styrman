#if canImport(UIKit)
import UIKit

/// One visit to Demo Mac. All responses and mutations belong to this instance.
@MainActor
final class DemoConnection: LocalDaemon {
    let host = "Demo Mac"
    private let now: Int64
    private let replyDelay: Duration
    private static let harbor = "/Users/demo/harbor"
    private static let beacon = "/Users/demo/beacon"
    private static let deckID = "demo-deck"
    private static let resultID = "demo-result"
    private let labels = DeckLabels(right: "Keep", left: "Reject", up: "Skip")
    private var cards = ["Green channel", "Amber channel", "Magenta channel"].enumerated().map {
        DeckItem(n: $0.offset, id: "spot-\($0.offset)", caption: $0.element, hasContext: true, label: nil)
    }
    private var deckCancelled = false
    private var resultApprovals: [ResultApproval] = []
    private var terminalBuffers: [String: String] = [:]
    private static let terminalIntro = "Demo Mac · Beacon\r\n$ cargo test\r\nrunning 3 tests\r\ntest result: ok. 3 passed; 0 failed\r\n\r\ndemo % "

    init(now: Date = .now, replyDelay: Duration = .milliseconds(1500)) {
        self.now = Int64(now.timeIntervalSince1970 * 1000)
        self.replyDelay = replyDelay
    }

    static func machines() -> Machines {
        Machines(offline: [DaemonConnection(local: DemoConnection())])
    }

    func start(on connection: DaemonConnection) {
        let seeds: [(id: String, agent: String, folder: String, title: String, status: String, activity: String, lead: String?)] = [
            ("demo-lead", "claude", Self.harbor, "Upload retries", "working", "Checking the retry cap", nil),
            ("demo-tests", "codex", Self.harbor, "Jitter tests", "working", "Testing delay bounds", "demo-lead"),
            ("demo-metrics", "antigravity", Self.harbor, "Retry metrics", "waiting", "Added a counter for dropped uploads", "demo-lead"),
            ("demo-approval", "codex", Self.beacon, "Reconnect tests", "needs_approval", "Run cargo test", nil),
            ("demo-question", "claude", Self.beacon, "Offline indicator", "needs_approval", "Choose when to show the offline banner", nil),
            ("demo-done", "antigravity", Self.harbor, "Release notes", "done", "Drafted the v0.4 changelog", nil),
        ]
        connection.receiveLocal(.sessions(seeds.enumerated().map { index, sample in
            SampleContent.session(id: sample.id, agent: sample.agent, cwd: sample.folder,
                                  name: sample.title, title: sample.title, status: sample.status, createdMs: now - 3_600_000,
                                  updatedMs: now - Int64(index + 1) * 60_000, lastSeq: 0,
                                  helperOf: sample.lead, preview: sample.activity, activity: sample.activity,
                                  acceptsPrompts: true)
        }))
        connection.decks = [deck.summary]
        connection.receiveLocal(.workItems(session: "demo-lead", items: [
            WorkItem(id: "demo-work-cap", session: "demo-lead", title: "Cap upload retries at five", stage: .writing,
                     note: "Codex is testing the delay bounds",
                     outline: ["Limit uploads to five retries", "Verify the delay bounds"],
                     helpers: ["demo-tests"], updatedMs: now - 120_000,
                     steps: [.init(stage: .writing, atMs: now - 1_200_000)],
                     latest: .init(text: "Codex: Testing delay bounds", atMs: now - 60_000),
                     status: "Testing the delay bounds"),
            WorkItem(id: "demo-work-counter", session: "demo-lead", title: "Counter for dropped uploads", stage: .ready,
                     note: "Checks green", helpers: ["demo-metrics"], commit: "4f2c9e1", updatedMs: now - 300_000,
                     helpersFinished: true,
                     steps: [.init(stage: .writing, atMs: now - 2_400_000), .init(stage: .review, atMs: now - 1_500_000),
                             .init(stage: .checks, atMs: now - 900_000), .init(stage: .ready, atMs: now - 300_000)],
                     latest: .init(text: "Checks: 12 tests pass", atMs: now - 300_000)),
        ]))
        // The session list's Work row and list (these items, a job waiting for
        // review and a night run under way), only when asked: the row would move
        // the demo list's rows, which tap tests and screenshots find by position.
        if ProcessInfo.processInfo.environment["STYR_DEMO_WORK"] == "1" {
            let demoWork = connection.work(for: "demo-lead").items
            connection.receiveLocal(.workOverview(WorkOverview(
                counts: .init(needsYou: 1, active: 2, ready: 1),
                entries: [
                    WorkEntry(group: .needsYou, kind: .job(.init(
                        run: "demo-run-deps", repo: Self.harbor, repoName: "harbor", job: "Weekly dependency bump",
                        outcome: "ready", waiting: "Waiting for your review", summary: "Bumped 4 crates")),
                        repo: "harbor", atMs: now - 600_000),
                ] + demoWork.filter { $0.stage == .writing }.map {
                    WorkEntry(group: .active, kind: .feature($0), repo: "harbor", atMs: $0.updatedMs)
                } + [
                    WorkEntry(group: .active, kind: .night(.init(
                        id: "demo-night", title: "Faster cold start", state: "building", folder: Self.beacon)),
                        repo: "beacon", atMs: now - 1_800_000),
                ] + demoWork.filter { $0.stage == .ready }.map {
                    WorkEntry(group: .recent, kind: .feature($0), repo: "harbor", atMs: $0.updatedMs)
                })))
        }
        for (id, text) in [
            ("demo-lead", "Cap upload retries at five attempts and check that the delays stay below 15 seconds."),
            ("demo-approval", "Run the reconnect tests once the heartbeat change is ready."),
            ("demo-question", "Add a banner when Beacon loses its connection."),
            ("demo-done", "Draft the v0.4 release notes."),
        ] {
            emit(.userMessage(text: text, fromPhone: true), session: id, on: connection)
        }
        reply("Codex is testing the retry bounds. Agy added a counter for uploads that exhaust all five attempts.",
              session: "demo-lead", on: connection)
        reply("I added tests for Wi-Fi handoffs and reconnect delays. Ready to run them.",
              session: "demo-approval", on: connection)
        emit(.permissionRequested(
            request: "demo-cargo-test",
            tool: ToolInfo(name: "Bash", kind: .execute, title: "Run cargo test",
                           input: .object(["command": .string("cargo test")]), locations: []),
            reason: "Verify the reconnect behavior.",
            options: [
                PermissionOption(id: "allow-once", kind: .allowOnce, label: "Allow once"),
                PermissionOption(id: "deny", kind: .rejectOnce, label: "Deny"),
            ], expiresAtMs: nil), session: "demo-approval", on: connection)
        let choices: [JSONValue] = [
            .object(["label": .string("Immediately")]),
            .object(["label": .string("After 3 seconds")]),
        ]
        emit(.permissionRequested(
            request: "demo-banner-question",
            tool: ToolInfo(name: "AskUserQuestion", kind: .other, title: "Offline indicator",
                           input: .object(["questions": .array([.object([
                            "question": .string("When should the offline banner appear?"),
                            "options": .array(choices),
                           ])])]), locations: []),
            reason: nil,
            options: [PermissionOption(id: "answer", kind: .other, label: "Answer")],
            expiresAtMs: nil), session: "demo-question", on: connection)
        reply("""
            The v0.4 changelog now covers faster reconnects and clearer upload errors.

            Next:
            - Draft a short release announcement
            - Review the upgrade notes
            """, session: "demo-done", on: connection)
    }

    func send(_ message: ClientMsg, on connection: DaemonConnection) -> Bool {
        switch message {
        case .sendPrompt(let id, let text, let promptID):
            emit(.userMessage(text: text, fromPhone: true, promptId: promptID), session: id, on: connection)
            let delay = replyDelay
            Task { [weak self, weak connection] in
                try? await Task.sleep(for: delay)
                guard let self, let connection, !Task.isCancelled else { return }
                self.reply("Thanks. I’ve added that to my notes for the next pass.", session: id, on: connection)
            }
        case .resolvePermission(let id, let request, let option):
            guard let item = connection.timeline(for: id).openPermissions.first(where: { $0.request == request })
            else { return false }
            let kind = item.options.first(where: { $0.id == option })?.kind
            guard let kind = kind ?? (option.hasPrefix("answer:") ? .other : nil) else { return false }
            emit(.permissionResolved(request: request, outcome: .selected(option: option, kind: kind),
                                     by: .phone("Demo")), session: id, on: connection)
            if let session = connection.session(id) {
                connection.receiveLocal(.sessionUpdated(SampleContent.session(
                    id: id, agent: session.agent.rawValue, cwd: session.cwd ?? Self.beacon,
                    name: session.name, title: session.title,
                    status: "waiting", createdMs: session.createdMs, updatedMs: Self.timestamp,
                    lastSeq: connection.timeline(for: id).lastSeq)))
            }
            let response = switch option {
            case "allow-once": "The demo test run passed all three reconnect tests."
            case "deny": "Test run skipped. I’ll leave the tests ready for later."
            default: "Got it. I’ll use that timing for the offline banner."
            }
            reply(response, session: id, on: connection)
        case .openShell(let session, let cwd, _, _, _):
            let id = UUID().uuidString
            terminalBuffers[id] = Self.terminalIntro
            connection.receiveLocal(.shellOpened(ShellInfo(id: id,
                cwd: (cwd == "~" ? nil : cwd) ?? session.flatMap { connection.session($0)?.cwd } ?? Self.beacon,
                name: "demo", openedMs: Self.timestamp)))
        case .attachShell(let id):
            if let buffer = terminalBuffers[id] { terminalFrame(id, buffer, full: true, on: connection) }
        case .shellInput(let id, let data):
            guard let buffer = terminalBuffers[id], let bytes = Data(base64Encoded: data) else { return false }
            let text = String(decoding: bytes, as: UTF8.self)
            let echo = if text.contains("\u{1B}") {
                ""
            } else {
                text.unicodeScalars.map { scalar in
                    switch scalar {
                    case "\r", "\n": "\r\nDemo terminal · commands are simulated\r\ndemo % "
                    case "\u{7F}": "\u{8} \u{8}"
                    default: scalar.value >= 32 ? String(scalar) : ""
                    }
                }.joined()
            }
            terminalBuffers[id] = String((buffer + echo).suffix(8_192))
            terminalFrame(id, echo, full: false, on: connection)
        case .closeShell(let id):
            terminalBuffers[id] = nil
            connection.receiveLocal(.shellClosed(shell: id, code: 0))
        case .getMorningBrief:
            connection.receiveLocal(.morningBrief(demoBrief))
        case .listSessions, .listShells, .shellResize, .subscribe, .unsubscribe, .markBriefSeen:
            break
        default:
            return false
        }
        return true
    }

    /// Demo Mac's night: three sessions worked, two wait for you, one broke.
    var demoBrief: MorningBrief {
        let hour: Int64 = 3_600_000
        return MorningBrief(
            sinceMs: now - 16 * hour, untilMs: now,
            worked: [
                .init(session: "demo-lead", agent: "claude", folder: "harbor", title: "Upload retries", turns: 6,
                      outcome: "Retries stop after five attempts; delays stay under 15 seconds.",
                      files: ["src/upload.rs", "src/retry.rs", "tests/retry.rs"], running: true, lastMs: now - 20 * 60_000),
                .init(session: "demo-metrics", agent: "antigravity", folder: "harbor", title: "Retry metrics", turns: 2,
                      outcome: "Added a counter for dropped uploads.", files: ["src/metrics.rs"], running: true,
                      lastMs: now - 2 * hour),
                .init(session: "demo-done", agent: "antigravity", folder: "harbor", title: "Release notes", turns: 3,
                      outcome: "Drafted the v0.4 changelog.", files: ["CHANGELOG.md"], running: false, lastMs: now - 5 * hour),
            ],
            waiting: [
                .init(kind: "question", session: "demo-question", deck: nil, title: "beacon · Offline indicator",
                      detail: "When should the offline banner appear?", sinceMs: now - 7 * hour),
                .init(kind: "approval", session: "demo-approval", deck: nil, title: "beacon · Reconnect tests",
                      detail: "Run cargo test", sinceMs: now - 3 * hour),
            ],
            broke: [
                .init(kind: "failed_turn", session: "demo-tests", title: "harbor · Jitter tests",
                      detail: "A delay bound test timed out after 60 seconds.", atMs: now - 4 * hour),
            ])
    }

    private static var timestamp: Int64 { Int64(Date().timeIntervalSince1970 * 1000) }

    private func emit(_ kind: EventKind, session id: String, on connection: DaemonConnection) {
        let timeline = connection.timeline(for: id)
        connection.receiveLocal(.event(Event(session: id, seq: timeline.lastSeq + 1, atMs: Self.timestamp,
                                             source: connection.session(id)?.agent.rawValue ?? "demo", kind: kind)))
    }

    private func reply(_ text: String, session id: String, on connection: DaemonConnection) {
        emit(.assistantMessage(id: UUID().uuidString, text: text, delta: false), session: id, on: connection)
    }

    private func terminalFrame(_ id: String, _ text: String, full: Bool, on connection: DaemonConnection) {
        connection.receiveLocal(.shellFrame(shell: id, data: Data(text.utf8).base64EncodedString(),
                                           full: full, cols: 80, rows: 24))
    }

    private var deck: DeckDetail {
        let answered = cards.filter(\.isAnswered).count
        let state: DeckState = deckCancelled ? .cancelled : answered == cards.count ? .done : .open
        return DeckDetail(id: Self.deckID, title: "Review fluorescence spots", source: "Harbor",
                          folder: Self.harbor, state: state, answered: answered, total: cards.count,
                          createdMs: now, labels: labels, items: cards)
    }

    private lazy var resultImage = SampleContent.spot(seed: 0, isContext: true).pngData() ?? Data()

    private var resultSummary: ResultSummary {
        let version = ResultVersion(version: 1, sha256: "", bytes: Int64(resultImage.count), mime: "image/png",
                                    session: "demo-lead", agent: "claude", sessionTitle: "Upload retries",
                                    machine: host, createdMs: now, caption: "Sample fluorescence spot with its surrounding field.")
        return ResultSummary(id: Self.resultID, folder: Self.harbor, path: "reviews/spot-preview.png",
                             name: "spot-preview.png", versions: 1, latest: version,
                             approved: resultApprovals.first, updatedMs: now)
    }

    func request(_ path: String, query: [URLQueryItem], method: String, body: Data?,
                 on connection: DaemonConnection) throws -> (Data, Int) {
        let deckPath = "v1/decks/\(Self.deckID)"
        let resultPath = "v1/results/\(Self.resultID)"
        if method == "GET", path == "v1/files" || path == "v1/files/read" {
            return DemoFiles.respond(path, query: query)
        }
        switch (method, path) {
        case ("GET", "v1/decks"):
            return (try DeckJSON.encoder.encode(DeckList(decks: [deck.summary])), 200)
        case ("GET", deckPath):
            return (try DeckJSON.encoder.encode(deck), 200)
        case ("POST", "\(deckPath)/answers"):
            guard !deckCancelled, let body,
                  let answer = try? DeckJSON.decoder.decode(DeckAnswerRequest.self, from: body),
                  let index = cards.firstIndex(where: { $0.id == answer.id }),
                  [labels.right, labels.left, labels.up, "unset"].contains(answer.label)
            else { return (Data(), 400) }
            cards[index].label = answer.label
            let detail = deck
            connection.decks = [detail.summary]
            return (try DeckJSON.encoder.encode(DeckAnswerResponse(answered: detail.answered,
                                                                   total: detail.total, state: detail.state)), 200)
        case ("POST", "\(deckPath)/cancel"):
            deckCancelled = true
            connection.decks = [deck.summary]
            return (try DeckJSON.encoder.encode(deck.summary), 200)
        case ("GET", "v1/results"):
            let result = resultSummary
            let matches = query.allSatisfy {
                switch $0.name {
                case "session": $0.value == result.latest.session
                case "folder": $0.value == result.folder
                default: true
                }
            }
            return (try ResultsJSON.encoder.encode(ResultList(results: matches ? [result] : [])), 200)
        case ("GET", resultPath), ("POST", "\(resultPath)/approve"):
            if method == "POST", resultApprovals.isEmpty {
                resultApprovals = [ResultApproval(version: 1, by: "Demo", personId: nil, atMs: Self.timestamp)]
            }
            let result = resultSummary
            let detail = ResultDetail(id: result.id, folder: result.folder, path: result.path, name: result.name,
                                      versions: [result.latest], approvals: resultApprovals)
            return (try ResultsJSON.encoder.encode(detail), 200)
        case ("GET", "\(resultPath)/file"):
            return (resultImage, 200)
        default:
            let parts = path.split(separator: "/")
            guard method == "GET", parts.count == 6, path.hasPrefix("\(deckPath)/items/"),
                  parts[5] == "image", let index = Int(parts[4]), cards.indices.contains(index)
            else { return (Data(), 404) }
            let context = query.contains { $0.name == "context" && $0.value == "1" }
            return (SampleContent.spot(seed: index, isContext: context).pngData() ?? Data(), 200)
        }
    }
}
#endif
