import SwiftUI
import Testing
import UIKit
@testable import Styrman

/// Renders key Styrman screens with deterministic fixture data to PNGs for visual
/// before/after comparison. Skipped on normal test runs; enable with:
/// `TEST_RUNNER_STYR_SNAPSHOTS=1` (optional `TEST_RUNNER_STYR_SNAPSHOT_DIR`,
/// `TEST_RUNNER_STYR_SNAPSHOT_TAG`).
@Suite(.serialized)
@MainActor
struct SnapshotTests {
    private static let phoneSize = CGSize(width: 393, height: 852)
    private static let macSize = CGSize(width: 1100, height: 760)
    private static let leadSessionId = "sess-harbor-claude"

    private struct Variant {
        let suffix: String
        let scheme: ColorScheme
        let uiStyle: UIUserInterfaceStyle
        let sizeCategory: DynamicTypeSize
        let uiCategory: UIContentSizeCategory
    }

    private static let variants: [Variant] = [
        Variant(
            suffix: "light",
            scheme: .light,
            uiStyle: .light,
            sizeCategory: .large,
            uiCategory: .large
        ),
        Variant(
            suffix: "dark",
            scheme: .dark,
            uiStyle: .dark,
            sizeCategory: .large,
            uiCategory: .large
        ),
        Variant(
            suffix: "ax2",
            scheme: .light,
            uiStyle: .light,
            sizeCategory: .accessibility2,
            uiCategory: .accessibilityExtraExtraLarge
        ),
    ]

    private var enabled: Bool {
        ProcessInfo.processInfo.environment["STYR_SNAPSHOTS"] == "1"
    }

    private var outputDir: URL {
        let env = ProcessInfo.processInfo.environment
        if let dir = env["STYR_SNAPSHOT_DIR"], !dir.isEmpty {
            return URL(fileURLWithPath: dir, isDirectory: true)
        }
        let tag = (env["STYR_SNAPSHOT_TAG"].flatMap { $0.isEmpty ? nil : $0 }) ?? "baseline"
        return FileManager.default.temporaryDirectory
            .appendingPathComponent("styrman-snapshots/\(tag)", isDirectory: true)
    }

    @Test func renderDemo() async throws {
        guard enabled || ProcessInfo.processInfo.environment["STYR_DEMO_SNAPSHOTS"] == "1"
        else { return }
        try FileManager.default.createDirectory(at: outputDir, withIntermediateDirectories: true)
        let demo = DemoConnection.machines()
        let live = Machines(offline: [])
        #if !targetEnvironment(macCatalyst)
        try await capture("demo-pairing", size: Self.phoneSize) {
            PairingView()
                .environment(live)
                .environment(live.current)
                .environment(\.startDemo, {})
        }
        try await capture("demo-sessions", size: Self.phoneSize) {
            DemoSessionList(onPair: {})
                .environment(demo)
                .environment(demo.current)
        }
        #endif
        try await capture("demo-deck", size: Self.phoneSize) {
            DeckView(deckId: "demo-deck", titleHint: "Review fluorescence spots")
                .macSheet()
                .environment(\.pairFromDemo, {})
                .environment(demo)
                .environment(demo.current)
        }
        try await capture("demo-finished", size: Self.phoneSize) {
            NavigationStack { SessionDetailView(sessionId: "demo-done") }
                .modifier(DemoBanner())
                .environment(\.pairFromDemo, {})
                .environment(demo)
                .environment(demo.current)
        }
        try await capture("demo-terminal", size: Self.phoneSize) {
            NavigationStack { TerminalScreen(place: .home) }
                .macSheet()
                .environment(\.pairFromDemo, {})
                .environment(demo)
                .environment(demo.current)
        }
        let harbor = "/Users/demo/harbor"
        let src = try await demo.current.listFiles(harbor + "/src")
        try await capture("demo-files", size: Self.phoneSize) {
            NavigationStack { FileBrowserView(start: harbor + "/src", sessionFolder: harbor, onAsk: { _ in }, fixture: src) }
                .environment(demo)
                .environment(demo.current)
        }
        for (name, file) in [("demo-file-code", "src/upload.rs"), ("demo-file-markdown", "README.md"),
                             ("demo-file-csv", "data/uploads.csv")] {
            let content = try await demo.current.readFile(harbor + "/" + file)
            try await capture(name, size: Self.phoneSize) {
                NavigationStack { FileViewer(path: harbor + "/" + file, sessionFolder: harbor, onAsk: { _ in }, fixture: content) }
                    .environment(demo)
                    .environment(demo.current)
            }
        }
    }

    @Test func renderResumePreview() async throws {
        guard enabled else { return }
        try FileManager.default.createDirectory(at: outputDir, withIntermediateDirectories: true)
        let notes = ResumeNotes(goal: "Make upload retry predictable",
                                findings: "The queue now retains failed entries. The simulator still needs a retry test.",
                                nextStep: "Add the retry regression test and run the suite.")
        let manifest = ResumeManifest(
            id: "01M92XVF1V2HFCH18R2VS0XKXP", session: Self.leadSessionId,
            host: "Studio Mac", agent: .claude, repo: "Harbor", remotes: ["example.test/harbor"],
            branch: "work/upload-retry", base: "43cc2a93554214cf9320cd37ece29c90e78c3216", notes: notes,
            files: [.init(path: "src/upload.rs", added: 31, removed: 8),
                    .init(path: "tests/retry.rs", added: 24, removed: 0)],
            unpushed: ["43cc2a9 Track the retry state"], bytes: 42_750
        )
        let source = ResumeSourcePreview(manifest: manifest, overLimit: false, warnings: [])
        let target = ResumeTargetPreview(path: "/Users/ana/work/harbor",
                                         branch: "styrman/resume-01M92XVF1V2HFCH18R2VS0XKXP",
                                         dirty: true, baseMissing: false,
                                         warnings: ["The target checkout has local changes. They stay in that checkout."])
        try await capture("resume-preview", size: Self.phoneSize) {
            NavigationStack {
                ScrollView {
                    ResumePreviewContent(source: source, target: target, notes: .constant(notes))
                        .padding(Theme.Spacing.lg)
                }
                .background(Theme.canvas)
                .navigationTitle("Continue on another Mac")
                .navigationBarTitleDisplayMode(.inline)
            }
        }
    }

    @Test func renderResults() async throws {
        guard enabled else { return }
        try FileManager.default.createDirectory(at: outputDir, withIntermediateDirectories: true)
        let machines = Machines.fixture()
        let conn = machines.current
        func version(_ n: Int, _ at: Int64, mime: String = "image/png", dirty: Bool = false) -> ResultVersion {
            ResultVersion(version: n, sha256: String(repeating: "\(n)a", count: 32), bytes: 182_000 + Int64(n) * 1000,
                          mime: mime, session: Self.leadSessionId, agent: n == 3 ? "codex" : "claude",
                          sessionTitle: "UMAP of the March batch", machine: "Studio Mac",
                          createdMs: 1_765_000_000_000 + at, caption: n == 3 ? "UMAP, batch effect removed" : nil,
                          command: "python scripts/umap.py data/counts.csv --out out/umap.png", guessed: n != 3,
                          inputs: [ResultInput(path: "scripts/umap.py", sha256: "9f2c41d07be3", bytes: 4_210),
                                   ResultInput(path: "data/counts.csv", sha256: "51aa0c9e7d12", bytes: 88_120_400)],
                          code: ResultCodeVersion(commit: "43cc2a93554214cf", branch: "main", dirty: dirty,
                                                  diffSha256: dirty ? "d00df00d" : nil))
        }
        let detail = ResultDetail(id: "r1", folder: "/Users/ana/work/harbor", path: "out/umap.png", name: "umap.png",
                                  versions: [version(3, 7_200_000, dirty: true), version(2, 3_600_000), version(1, 0)],
                                  approvals: [ResultApproval(version: 2, by: "Ada Lindqvist", personId: "p1",
                                                             atMs: 1_765_000_000_000 + 5_000_000)])
        let summaries = [
            ResultSummary(id: "r1", folder: detail.folder, path: detail.path, name: detail.name, versions: 3,
                          latest: detail.versions[0], approved: detail.approvals.first, updatedMs: 1_765_007_200_000),
            ResultSummary(id: "r2", folder: detail.folder, path: "reports/qc.pdf", name: "qc.pdf", versions: 1,
                          latest: version(1, 100, mime: "application/pdf"), approved: nil, updatedMs: 1_765_000_000_100),
            ResultSummary(id: "r3", folder: "/Users/ana/work/microscopy", path: "figures/segmentation.png",
                          name: "segmentation.png", versions: 2, latest: version(2, 50), approved: nil,
                          updatedMs: 1_765_000_000_050),
        ]
        try await capture("results", size: Self.phoneSize) {
            ResultsView(fixture: summaries).environment(machines)
        }
        try await capture("result-detail", size: Self.phoneSize) {
            NavigationStack {
                ResultDetailView(id: "r1", title: "umap.png", fixture: detail).environment(conn)
            }
        }
        try await capture("result-provenance", size: Self.phoneSize) {
            ProvenanceSheet(detail: detail, version: detail.versions[0])
        }
    }

    @Test func renderCardDeck() async throws {
        guard enabled else { return }
        try FileManager.default.createDirectory(at: outputDir, withIntermediateDirectories: true)
        let machines = Machines.fixture()
        let conn = machines.current
        let detail = DaemonConnection.fixtureDeck
        let images = DaemonConnection.fixtureDeckImages(for: detail)

        // 1. Deck mid-way (light, dark, ax2)
        let midway = DeckController(
            fixtureDetail: detail,
            cropImages: images.crops,
            contextImages: images.contexts,
            startIndex: 12
        )
        try await capture("deck-midway", size: Self.phoneSize) {
            DeckView(deckId: detail.id, titleHint: detail.title, fixtureController: midway)
                .environment(conn)
        }

        // 2. Card being dragged right (tilted, green tint + REAL stamp + next card underneath)
        let dragging = DeckController(
            fixtureDetail: detail,
            cropImages: images.crops,
            contextImages: images.contexts,
            startIndex: 12
        )
        try await capture("deck-drag-right", size: Self.phoneSize) {
            DeckView(
                deckId: detail.id,
                titleHint: detail.title,
                fixtureController: dragging,
                previewDrag: CGSize(width: 115, height: -10)
            )
            .environment(conn)
        }

        // 3. Done state ("All 40 labelled", Undo still possible, Done)
        let done = DeckController(
            fixtureDetail: detail,
            cropImages: images.crops,
            contextImages: images.contexts,
            startIndex: detail.items.count
        )
        try await capture("deck-done", size: Self.phoneSize) {
            DeckView(deckId: detail.id, titleHint: detail.title, fixtureController: done)
                .environment(conn)
        }

        // 4. Inbox row showing open deck ("Pictor · Batch 12 · 29 to go" / stack icon)
        try await capture("deck-inbox", size: Self.phoneSize) {
            NavigationStack {
                InboxView(open: { _ in })
                    .environment(machines)
            }
        }
    }

    @Test func renderCrewAndFleet() async throws {
        guard enabled else { return }
        try FileManager.default.createDirectory(at: outputDir, withIntermediateDirectories: true)

        func makeSession(
            id: String,
            agent: String,
            cwd: String,
            name: String,
            status: String,
            helperOf: String? = nil,
            askedBy: String? = nil,
            activity: String? = nil,
            createdMs: Int64,
            updatedMs: Int64
        ) -> SessionSummary {
            var obj: [String: Any] = [
                "id": id,
                "agent": agent,
                "native_id": "native-\(id)",
                "cwd": cwd,
                "shared": true,
                "status": status,
                "name": name,
                "created_ms": createdMs,
                "updated_ms": updatedMs,
                "last_seq": 4,
                "accepts_prompts": status != "done",
            ]
            if let helperOf { obj["helper_of"] = helperOf }
            if let askedBy { obj["asked_by"] = askedBy }
            if let activity { obj["activity"] = activity }
            let data = try! JSONSerialization.data(withJSONObject: obj)
            return try! JSONDecoder().decode(SessionSummary.self, from: data)
        }

        let nowMs: Int64 = Int64(Date().timeIntervalSince1970 * 1000)
        let lead = makeSession(
            id: "crew-lead",
            agent: "claude",
            cwd: "/Users/me/work/harbor",
            name: "Retry queue",
            status: "working",
            askedBy: "crew-asker",
            activity: "Integrating helper patches",
            createdMs: nowMs - 1_800_000,
            updatedMs: nowMs - 20_000
        )
        let helperWorking = makeSession(
            id: "crew-h1",
            agent: "codex",
            cwd: "/Users/me/work/harbor",
            name: "Jitter tests",
            status: "working",
            helperOf: "crew-lead",
            activity: "Running cargo test",
            createdMs: nowMs - 1_200_000,
            updatedMs: nowMs - 5_000
        )
        let helperWaiting = makeSession(
            id: "crew-h2",
            agent: "antigravity",
            cwd: "/Users/me/work/harbor",
            name: "Metrics",
            status: "needs_approval",
            helperOf: "crew-lead",
            activity: "Waiting for approval",
            createdMs: nowMs - 1_100_000,
            updatedMs: nowMs - 10_000
        )
        let asker = makeSession(
            id: "crew-asker",
            agent: "claude",
            cwd: "/Users/me/work/beacon",
            name: "Relay",
            status: "waiting",
            activity: "Waiting on harbor",
            createdMs: nowMs - 2_400_000,
            updatedMs: nowMs - 60_000
        )

        let crewGraph = CrewGraph(
            lead: CrewMember(session: lead, role: .lead, isCurrent: true, traffic: .none),
            helpers: [
                CrewMember(session: helperWorking, role: .helper, isCurrent: false, traffic: .outbound),
                CrewMember(session: helperWaiting, role: .helper, isCurrent: false, traffic: .inbound),
            ],
            askedBy: CrewMember(session: asker, role: .askedBy, isCurrent: false, traffic: .none)
        )

        // 1. Crew strip at top of a session (2 helpers: one working, one waiting + askedBy dashed line)
        let machines = Machines.fixture()
        let conn = machines.current
        try await capture("crew-strip", size: Self.phoneSize) {
            NavigationStack {
                VStack(spacing: 0) {
                    CrewStripView(graph: crewGraph, fixturePhase: 0.42)
                        .environment(\.horizontalSizeClass, .compact)
                    ScrollView {
                        VStack(alignment: .leading, spacing: Theme.Spacing.md) {
                            Text("I asked Codex to verify the backoff jitter bounds and agy to audit the Prometheus metrics exporter.")
                                .font(.body)
                                .foregroundStyle(Theme.textPrimary)
                                .padding(Theme.Spacing.md)
                                .frame(maxWidth: .infinity, alignment: .leading)
                                .styrmanCard()
                        }
                        .padding(Theme.Spacing.lg)
                    }
                    .background(Theme.canvas)
                }
                .navigationTitle("Retry queue")
                .navigationBarTitleDisplayMode(.inline)
            }
            .environment(machines)
            .environment(conn)
        }

        // 1b. Regular width (Mac/iPad) with the crew collapsed to the compact row
        let wideKey = "crewWeb.collapsed"
        let previousWide = UserDefaults.standard.object(forKey: wideKey)
        UserDefaults.standard.set(true, forKey: wideKey)
        defer {
            if let previousWide { UserDefaults.standard.set(previousWide, forKey: wideKey) }
            else { UserDefaults.standard.removeObject(forKey: wideKey) }
        }
        try await capture("crew-strip-wide-collapsed", size: Self.macSize) {
            VStack(spacing: 0) {
                CrewStripView(graph: crewGraph, fixturePhase: 0.42)
                    .environment(\.horizontalSizeClass, .regular)
                Spacer(minLength: 0)
            }
            .background(Theme.canvas)
        }

        // 2. Fleet view across two Macs (waiting-for-you first, working, finished settled & faded)
        let studioFleet = FleetModel.build(connections: [conn])
        let laptopConn = DaemonConnection.fixture(host: "macbook", deviceId: "fixture-macbook", empty: true)
        let laptopLead = makeSession(
            id: "laptop-lead",
            agent: "codex",
            cwd: "/Users/me/work/pictor",
            name: "Spot deck",
            status: "working",
            activity: "Exporting 40 crops",
            createdMs: nowMs - 600_000,
            updatedMs: nowMs - 15_000
        )
        let laptopHelper = makeSession(
            id: "laptop-h1",
            agent: "antigravity",
            cwd: "/Users/me/work/pictor",
            name: "QC check",
            status: "working",
            helperOf: "laptop-lead",
            activity: "Checking contrast",
            createdMs: nowMs - 500_000,
            updatedMs: nowMs - 8_000
        )
        laptopConn.applyFixture(state: .connected, sessions: [laptopLead, laptopHelper], sessionsLoaded: true)
        let combinedFleet = studioFleet + FleetModel.build(connections: [laptopConn])

        try await capture("fleet", size: Self.macSize) {
            FleetView(
                onOpenSession: { _ in },
                fixtureMachines: combinedFleet,
                fixturePhase: 0.38
            )
            .environment(machines)
        }
    }

    @Test func renderClaims() async throws {
        guard enabled else { return }
        try FileManager.default.createDirectory(at: outputDir, withIntermediateDirectories: true)
        let machines = Machines.fixture()
        let conn = machines.current

        // 1. Team Inbox with Mine / Unclaimed / All filter, "Claimed by Bob Patel", and "Claim" buttons
        try await capture("claim-inbox", size: Self.phoneSize) {
            NavigationStack {
                InboxView(open: { _ in })
                    .environment(machines)
            }
        }

        // 2. Claim detail sheet with teammate notes thread and "Hand off to…"
        try await capture("claim-detail", size: Self.phoneSize) {
            ClaimDetailSheet(
                kind: .session,
                itemId: Self.leadSessionId,
                itemTitle: "harbor"
            )
            .environment(conn)
        }
    }

    @Test func renderAllScreens() async throws {
        guard enabled else { return }

        let dir = outputDir
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)

        let machines = Machines.fixture()
        let conn = machines.current
        let emptyMachines = Machines.fixture(empty: true)

        // 1. Session list (phone width, single-column NavigationStack)
        try await capture("list", size: Self.phoneSize) {
            SessionListView(snapshotSingleColumn: true)
                .environment(machines)
        }

        // 2. Conversation with long Markdown answer + open approval card
        try await capture("conversation", size: Self.phoneSize) {
            NavigationStack {
                SessionDetailView(sessionId: Self.leadSessionId)
                    .environment(machines)
                    .environment(conn)
            }
        }

        // 3. Inbox (approvals + waiting + digest)
        try await capture("inbox", size: Self.phoneSize) {
            NavigationStack {
                InboxView(open: { _ in })
                    .environment(machines)
            }
        }

        // 4. Goal brief (lead + 2 helpers, rev 2 vs rev 1)
        try await capture("brief", size: Self.phoneSize) {
            NavigationStack {
                BriefView(session: Self.leadSessionId, open: { _ in })
                    .environment(machines)
            }
        }

        // 5. Command view
        try await capture("command", size: Self.phoneSize) {
            CommandView(open: { _ in }, close: {})
                .environment(machines)
        }

        // 6. Changes sheet (uncommitted diffs + checkpoint)
        try await capture("changes", size: Self.phoneSize) {
            ChangesSheet(sessionId: Self.leadSessionId, agent: .claude, cwd: "/Users/me/work/harbor")
                .environment(machines)
                .environment(conn)
        }

        // 6b. A review being written: bubbles under lines, the pending list, the bar.
        if let file = conn.changes[Self.leadSessionId]?.files.first {
            let lines = file.lines.compactMap(ReviewLine.init)
            var review = ReviewDraft()
            if let l = lines.first(where: { $0.kind == .added }) { review.set("Rename this to something clearer.", path: file.path, lines: [l]) }
            if let l = lines.first(where: { $0.kind == .removed }) { review.set("Why did this go?", path: file.path, lines: [l]) }
            if lines.count > 3 { review.set("Can these be one call?", path: file.path, lines: Array(lines[1...3])) }
            review.save(session: Self.leadSessionId)
            defer { ReviewDraft().save(session: Self.leadSessionId) }
            try await capture("changes-review", size: Self.phoneSize) {
                ChangesSheet(sessionId: Self.leadSessionId, agent: .claude, cwd: "/Users/me/work/harbor")
                    .environment(machines)
                    .environment(conn)
            }
            try await capture("file-review", size: Self.phoneSize) {
                NavigationStack {
                    FileReviewView(file: file, agent: .claude, review: .constant(review))
                }
            }
            try await capture("review-message", size: Self.phoneSize) {
                ScrollView { ReplyText(raw: ReviewMessage.compose(review), selectable: true).padding() }
                    .background(Theme.canvas)
            }
        }

        // 7. Settings
        try await capture("settings", size: Self.phoneSize) {
            NavigationStack {
                SettingsView()
                    .environment(machines)
            }
        }

        // 8. Empty states (list + inbox + usage)
        try await capture("empty-list", size: Self.phoneSize) {
            SessionListView(snapshotSingleColumn: true)
                .environment(emptyMachines)
        }
        try await capture("empty-inbox", size: Self.phoneSize) {
            NavigationStack {
                InboxView(open: { _ in })
                    .environment(emptyMachines)
            }
        }
        try await capture("empty-usage", size: Self.phoneSize) {
            UsageView()
                .environment(emptyMachines)
                .environment(emptyMachines.current)
        }

        // 9. Restyled sheets (Usage, Ask another agent, Revert, Rules)
        try await capture("usage", size: Self.phoneSize) {
            UsageView()
                .environment(machines)
                .environment(conn)
        }
        try await capture("ask-peers", size: Self.phoneSize) {
            AskPeersSheet(sessionId: Self.leadSessionId, ask: { _ in })
                .environment(machines)
                .environment(conn)
        }
        try await capture("revert", size: Self.phoneSize) {
            RevertPreviewSheet(
                sessionId: Self.leadSessionId,
                agent: .claude,
                seq: 1,
                title: "Cap the upload retry queue with exponential backoff"
            )
            .environment(machines)
            .environment(conn)
        }
        try await capture("rules", size: Self.phoneSize) {
            RulesView()
                .environment(machines)
                .environment(conn)
        }

        // 10. Team mode (People screen + Sign-in pairing step; Inbox already shows the admin approval card)
        try await capture("people", size: Self.phoneSize) {
            PeopleView(connection: conn)
                .environment(machines)
        }
        try await capture("signin-pairing", size: Self.phoneSize) {
            let link = PairingLink(
                wsURL: URL(string: "ws://studio.ts.net:4719/v1/ws")!,
                code: "ABCD-1234",
                host: "studio",
                requiresSignIn: true
            )
            let challenge = SignInChallenge(
                nonce: "fixture-nonce-1",
                expiresMs: Int64(Date().timeIntervalSince1970 * 1000) + 300_000,
                providers: [
                    SignInProvider(provider: "google", clientId: "12345-fixture.apps.googleusercontent.com"),
                    SignInProvider(provider: "microsoft", clientId: "ms-fixture-client-id", authority: "organizations")
                ]
            )
            return ConfirmPairingView(link: link, fixtureChallenge: challenge)
                .environment(machines)
        }

        // 11. Workspace approval levels (prefix editor + workspace rules list; conversation/inbox show "Always allow in harbor…")
        if let harborWs = conn.teamWorkspaces.first {
            try await capture("levels-prefix-editor", size: Self.phoneSize) {
                let tool = ToolInfo(
                    name: "Bash",
                    kind: .execute,
                    title: "Run cargo test --workspace -- --nocapture",
                    input: .object(["command": .string("cargo test --workspace -- --nocapture")]),
                    locations: []
                )
                return AlwaysAllowWorkspaceSheet(
                    workspace: harborWs,
                    tool: tool,
                    command: "cargo test --workspace -- --nocapture",
                    onAllowAndSave: { _, _ in }
                )
            }
        }
        try await capture("levels-rules", size: Self.phoneSize) {
            NavigationStack {
                WorkspaceRulesView(connection: conn)
                    .environment(machines)
            }
        }

        // 12. Mac split (real NavigationSplitView at 1100x760 with lead session open)
        try await capture("mac-split", size: Self.macSize) {
            let splitMachines = Machines.fixture()
            splitMachines.requestedSession = Self.leadSessionId
            return SessionListView()
                .environment(splitMachines)
        }
    }

    @Test func renderOwnTerminal() async throws {
        guard enabled else { return }
        try FileManager.default.createDirectory(at: outputDir, withIntermediateDirectories: true)
        let machines = Machines.fixture()
        let conn = machines.current
        let shell = ShellInfo(id: "sh-01", cwd: "/Users/ana/work/harbor", name: "zsh", openedMs: 1_765_000_000_000)
        conn.applyShellFixture([
            shell,
            ShellInfo(id: "sh-02", cwd: "/Users/ana", name: "zsh", openedMs: 1_765_000_100_000),
        ])
        let esc = "\u{1B}"
        let prompt = "\(esc)[1;32mana@studio\(esc)[0m \(esc)[1;34m~/work/harbor\(esc)[0m (\(esc)[35mwork/upload-retry\(esc)[0m) % "
        let screen = [
            prompt + "git status --short",
            " \(esc)[31mM\(esc)[0m src/upload.rs",
            "\(esc)[31m??\(esc)[0m tests/retry.rs",
            prompt + "cargo test -q retry",
            "",
            "running 4 tests",
            "....",
            "test result: \(esc)[32mok\(esc)[0m. 4 passed; 0 failed; 0 ignored",
            "",
            prompt + "ls",
            "Cargo.toml  README.md  \(esc)[1;34msrc\(esc)[0m  \(esc)[1;34mtests\(esc)[0m",
            prompt,
        ].joined(separator: "\r\n")
        try await capture("terminal", size: Self.phoneSize) {
            NavigationStack {
                TerminalScreen(place: .open(shell), fixture: (shell, screen))
            }
            .environment(conn)
        }
        try await capture("terminal-mac", size: Self.macSize) {
            NavigationStack {
                TerminalScreen(place: .open(shell), fixture: (shell, screen))
            }
            .environment(conn)
        }
        try await capture("terminals", size: Self.phoneSize) {
            TerminalsSheet().environment(machines)
        }
    }

    @Test func renderMorningBrief() async throws {
        guard enabled else { return }
        try FileManager.default.createDirectory(at: outputDir, withIntermediateDirectories: true)
        let machines = Machines.fixture()
        let brief = DemoConnection(now: Date(timeIntervalSince1970: 1_800_000_000)).demoBrief
        try await capture("morning-brief", size: Self.phoneSize) {
            NavigationStack {
                MorningBriefView(fixture: [(brief: brief, connection: machines.current)])
            }
            .environment(machines)
        }
    }

    @Test func renderNightRuns() async throws {
        guard enabled else { return }
        try FileManager.default.createDirectory(at: outputDir, withIntermediateDirectories: true)

        let machines = Machines.fixture()
        let conn = machines.current
        let nights = DaemonConnection.fixtureNights
        let tonight = nights[0]
        let verdict = nights[1]
        let explore = nights[2]
        // Fixed midpoint of tonight's 18:00..07:30 window (~01:15) for deterministic "Now" marker.
        let fixedNow = Date(timeIntervalSince1970: TimeInterval((tonight.startAtMs ?? 0) + 27_000_000) / 1000)

        try await capture("nights-list", size: Self.phoneSize) {
            NightsView(fixture: nights)
                .environment(machines)
        }

        try await capture("nights-tonight", size: Self.phoneSize) {
            NavigationStack {
                NightDetailView(
                    id: tonight.id,
                    title: tonight.title,
                    fixture: tonight,
                    fixtureNow: fixedNow,
                    initialTab: .tonight
                )
                .environment(machines)
                .environment(conn)
            }
        }

        try await capture("nights-verdict", size: Self.phoneSize) {
            NavigationStack {
                NightDetailView(
                    id: verdict.id,
                    title: verdict.title,
                    fixture: verdict,
                    fixtureNow: fixedNow,
                    initialTab: .verdict
                )
                .environment(machines)
                .environment(conn)
            }
        }

        try await capture("nights-explore-tonight", size: Self.phoneSize) {
            NavigationStack {
                NightDetailView(
                    id: explore.id,
                    title: explore.title,
                    fixture: explore,
                    fixtureNow: fixedNow,
                    initialTab: .tonight
                )
                .environment(machines)
                .environment(conn)
            }
        }

        try await capture("nights-notebook", size: Self.phoneSize) {
            NavigationStack {
                NightDetailView(
                    id: explore.id,
                    title: explore.title,
                    fixture: explore,
                    fixtureNow: fixedNow,
                    initialTab: .notebook
                )
                .environment(machines)
                .environment(conn)
            }
        }
    }

    private struct SnapshotContainer<Content: View>: View {
        let size: CGSize
        let scheme: ColorScheme
        let sizeCategory: DynamicTypeSize
        let content: Content

        var body: some View {
            ZStack {
                Theme.canvas.ignoresSafeArea()
                content
            }
            .frame(width: size.width, height: size.height)
            .environment(\.colorScheme, scheme)
            .environment(\.dynamicTypeSize, sizeCategory)
        }
    }

    private func capture<V: View>(_ name: String, size: CGSize, @ViewBuilder content: () -> V) async throws {
        let dir = outputDir
        let scene = UIApplication.shared.connectedScenes
            .compactMap { $0 as? UIWindowScene }
            .first

        for v in Self.variants {
            let root = SnapshotContainer(
                size: size,
                scheme: v.scheme,
                sizeCategory: v.sizeCategory,
                content: content()
            )

            let host = UIHostingController(rootView: root)
            host.overrideUserInterfaceStyle = v.uiStyle
            host.traitOverrides.userInterfaceStyle = v.uiStyle
            host.traitOverrides.preferredContentSizeCategory = v.uiCategory
            host.view.frame = CGRect(origin: .zero, size: size)
            host.view.backgroundColor = .clear

            let window: UIWindow
            if let scene {
                window = UIWindow(windowScene: scene)
            } else {
                window = UIWindow(frame: CGRect(origin: .zero, size: size))
            }
            window.frame = CGRect(origin: .zero, size: size)
            window.overrideUserInterfaceStyle = v.uiStyle
            window.traitOverrides.userInterfaceStyle = v.uiStyle
            window.traitOverrides.preferredContentSizeCategory = v.uiCategory
            window.rootViewController = host
            window.isHidden = false
            window.layoutIfNeeded()
            host.view.setNeedsLayout()
            host.view.layoutIfNeeded()

            // Give SwiftUI List/Form/ScrollView/LazyVStack a beat to materialize cells.
            try await Task.sleep(for: .milliseconds(150))
            window.layoutIfNeeded()

            let format = UIGraphicsImageRendererFormat()
            format.scale = 2.0
            format.opaque = true
            let renderer = UIGraphicsImageRenderer(size: size, format: format)
            let image = renderer.image { ctx in
                if !window.drawHierarchy(in: CGRect(origin: .zero, size: size), afterScreenUpdates: true) {
                    window.layer.render(in: ctx.cgContext)
                }
            }

            window.isHidden = true
            window.rootViewController = nil

            let data = try #require(image.pngData(), "PNG encoding failed for \(name)-\(v.suffix)")
            let url = dir.appendingPathComponent("\(name)-\(v.suffix).png")
            try data.write(to: url, options: .atomic)
        }
    }
}
