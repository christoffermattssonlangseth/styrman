#if DEBUG
import Foundation
import UIKit

@MainActor
extension DaemonConnection {
    /// Offline connection populated with realistic fixture sessions, timelines, brief,
    /// digest, uncommitted changes and checkpoints (no socket, Keychain, or network).
    static func fixture(
        host: String = "studio",
        deviceId: String = "fixture-studio",
        empty: Bool = false
    ) -> DaemonConnection {
        let creds = Credentials(
            wsURL: URL(string: "ws://\(host).ts.net:4719/v1/ws")!,
            token: "sd1.\(deviceId).fixture",
            deviceId: deviceId,
            host: host
        )
        let conn = DaemonConnection(fixtureCredentials: creds)
        if empty {
            conn.applyFixture(state: .connected, sessions: [], sessionsLoaded: true)
            return conn
        }

        // Fixed anchor timestamp so relative times and ordering stay deterministic.
        let nowMs: Int64 = Int64(Date().timeIntervalSince1970 * 1000)
        let minMs: Int64 = 60_000

        let harborLead = decodeSession(
            id: "sess-harbor-claude",
            agent: "claude",
            cwd: "/Users/me/work/harbor",
            name: "Retry queue",
            title: "Add bounded exponential backoff",
            status: "needs_approval",
            createdMs: nowMs - 45 * minMs,
            updatedMs: nowMs - 2 * minMs,
            lastSeq: 6,
            preview: "Run `cargo test --workspace` to verify the retry cap.",
            activity: "Waiting for approval"
        )
        let harborHelperCodex = decodeSession(
            id: "sess-harbor-codex",
            agent: "codex",
            cwd: "/Users/me/work/harbor",
            name: "Jitter tests",
            title: "Verify backoff jitter bounds",
            status: "working",
            createdMs: nowMs - 30 * minMs,
            updatedMs: nowMs - 1 * minMs,
            lastSeq: 3,
            helperOf: "sess-harbor-claude",
            preview: "Running property tests on jitter distribution…",
            activity: "Running cargo test"
        )
        let harborHelperAgy = decodeSession(
            id: "sess-harbor-agy",
            agent: "antigravity",
            cwd: "/Users/me/work/harbor",
            name: "Metrics review",
            title: "Audit retry counters",
            status: "waiting",
            createdMs: nowMs - 25 * minMs,
            updatedMs: nowMs - 5 * minMs,
            lastSeq: 2,
            helperOf: "sess-harbor-claude",
            preview: "Added `retry_exhausted_total` to the Prometheus exporter."
        )
        let beaconWorking = decodeSession(
            id: "sess-beacon-claude",
            agent: "claude",
            cwd: "/Users/me/work/beacon",
            name: "Relay heartbeat",
            title: "Keep WebSocket alive across Wi-Fi handoffs",
            status: "working",
            createdMs: nowMs - 40 * minMs,
            updatedMs: nowMs - 1 * minMs,
            lastSeq: 4,
            preview: "Testing reconnect jitter after network switch…",
            activity: "Tacking"
        )
        let beaconCodex = decodeSession(
            id: "sess-beacon-codex",
            agent: "codex",
            cwd: "/Users/me/work/beacon",
            name: "TLS pin rotation",
            title: "Rotate LAN certificate fingerprints",
            status: "waiting",
            createdMs: nowMs - 90 * minMs,
            updatedMs: nowMs - 6 * minMs,
            lastSeq: 3,
            preview: "Dual-pinning is in place; ready to roll out to the relay."
        )
        let lighthouseAgy = decodeSession(
            id: "sess-lighthouse-agy",
            agent: "antigravity",
            cwd: "/Users/me/work/lighthouse",
            name: "Index migration",
            title: "Rebuild FTS5 index",
            status: "error",
            createdMs: nowMs - 60 * minMs,
            updatedMs: nowMs - 4 * minMs,
            lastSeq: 2,
            preview: "SQLite returned SQLITE_BUSY while rebuilding index."
        )
        let lighthouseDone = decodeSession(
            id: "sess-lighthouse-claude",
            agent: "claude",
            cwd: "/Users/me/work/lighthouse",
            name: "Release notes",
            title: "Draft v0.4 changelog",
            status: "done",
            createdMs: nowMs - 180 * minMs,
            updatedMs: nowMs - 50 * minMs,
            lastSeq: 2,
            preview: "Drafted the v0.4 changelog in `CHANGELOG.md`."
        )

        let longAnswer = """
        I capped the retry queue at **5 attempts** with full-jitter exponential backoff (`200ms` base, `15s` ceiling) in `src/queue/retry.rs`.

        Key changes:
        - Replaced the unbounded `VecDeque` with a bounded ring buffer (`MAX_INFLIGHT = 256`).
        - Switched `Client::upload` to call `self.retry(req)` so transient `503` responses back off cleanly.
        - Recorded a `retry_exhausted_total` metric whenever an item is dropped.

        ```rust
        pub fn backoff_ms(attempt: u32) -> u64 {
            let exp = 200u64.saturating_mul(1u64 << attempt.min(6));
            exp.min(15_000)
        }
        ```

        Ready to run the full workspace test suite before committing.
        """

        let harborEvents: [Event] = [
            Event(
                session: harborLead.id,
                seq: 1,
                atMs: nowMs - 20 * minMs,
                source: "remote",
                kind: .userMessage(
                    text: "Cap the upload retry queue with exponential backoff and add tests.",
                    fromPhone: true,
                    promptId: "p-1"
                )
            ),
            Event(
                session: harborLead.id,
                seq: 2,
                atMs: nowMs - 18 * minMs,
                source: "claude",
                kind: .toolCall(
                    call: "tc-1",
                    tool: ToolInfo(
                        name: "Read",
                        kind: .read,
                        title: "Read src/queue/retry.rs",
                        input: .object(["file_path": .string("src/queue/retry.rs")]),
                        locations: ["src/queue/retry.rs"]
                    ),
                    status: .completed,
                    output: nil
                )
            ),
            Event(
                session: harborLead.id,
                seq: 3,
                atMs: nowMs - 14 * minMs,
                source: "claude",
                kind: .toolCall(
                    call: "tc-2",
                    tool: ToolInfo(
                        name: "Edit",
                        kind: .edit,
                        title: "Edit src/queue/retry.rs",
                        input: .object(["file_path": .string("src/queue/retry.rs")]),
                        locations: ["src/queue/retry.rs"]
                    ),
                    status: .completed,
                    output: nil
                )
            ),
            Event(
                session: harborLead.id,
                seq: 4,
                atMs: nowMs - 5 * minMs,
                source: "claude",
                kind: .assistantMessage(id: "msg-1", text: longAnswer, delta: false)
            ),
            Event(
                session: harborLead.id,
                seq: 5,
                atMs: nowMs - 4 * minMs,
                source: "claude",
                kind: .turnEnded(reason: "end_turn", lastMessage: longAnswer)
            ),
            Event(
                session: harborLead.id,
                seq: 6,
                atMs: nowMs - 3 * minMs,
                source: "remote",
                kind: .userMessage(text: "Run the workspace tests now.", fromPhone: true, promptId: "p-2")
            ),
            Event(
                session: harborLead.id,
                seq: 7,
                atMs: nowMs - 2 * minMs,
                source: "claude",
                kind: .permissionRequested(
                    request: "req-cargo-test",
                    tool: ToolInfo(
                        name: "Bash",
                        kind: .execute,
                        title: "Run cargo test --workspace",
                        input: .object([
                            "command": .string("cargo test --workspace -- --nocapture"),
                            "description": .string("Run workspace tests for retry queue")
                        ]),
                        locations: []
                    ),
                    reason: "Run the test suite to verify the retry cap and jitter bounds.",
                    options: [
                        PermissionOption(id: "allow-once", kind: .allowOnce, label: "Allow once"),
                        PermissionOption(id: "allow-always", kind: .allowAlways, label: "Allow in harbor"),
                        PermissionOption(id: "deny", kind: .rejectOnce, label: "Deny")
                    ],
                    expiresAtMs: nowMs + 2 * minMs
                )
            )
        ]

        let beaconEvents: [Event] = [
            Event(
                session: beaconCodex.id,
                seq: 1,
                atMs: nowMs - 15 * minMs,
                source: "remote",
                kind: .userMessage(text: "Add dual-pinning so LAN cert rotation doesn't drop phones.", fromPhone: true)
            ),
            Event(
                session: beaconCodex.id,
                seq: 2,
                atMs: nowMs - 6 * minMs,
                source: "codex",
                kind: .assistantMessage(
                    id: "msg-b1",
                    text: "Dual-pinning is wired in `LanPinner`: phones now accept both the active and next SHA-256 fingerprint for 24 hours. All 14 TLS tests pass.",
                    delta: false
                )
            )
        ]

        let helperAgyEvents: [Event] = [
            Event(
                session: harborHelperAgy.id,
                seq: 1,
                atMs: nowMs - 12 * minMs,
                source: "antigravity",
                kind: .assistantMessage(
                    id: "msg-ha1",
                    text: "Audited the retry counters and exposed `retry_exhausted_total` and `retry_backoff_ms` histograms.",
                    delta: false
                )
            )
        ]

        let helperCodexEvents: [Event] = [
            Event(
                session: harborHelperCodex.id,
                seq: 1,
                atMs: nowMs - 10 * minMs,
                source: "codex",
                kind: .assistantMessage(
                    id: "msg-hc1",
                    text: "Checking 10,000 jitter samples to confirm no attempt exceeds 15,000ms.",
                    delta: false
                )
            )
        ]

        let brief = Brief(
            session: harborLead.id,
            text: "Ship bounded exponential backoff for Harbor uploads with full jitter, metrics, and property tests. Keep p99 retry latency under 15s and drop after 5 attempts.",
            rev: 2,
            updatedMs: nowMs - 8 * minMs,
            sent: [
                harborLead.id: 2,
                harborHelperCodex.id: 2,
                harborHelperAgy.id: 1
            ]
        )

        let sampleDiff = """
        diff --git a/src/queue/retry.rs b/src/queue/retry.rs
        index 3b18e51..a9f4c2d 100644
        --- a/src/queue/retry.rs
        +++ b/src/queue/retry.rs
        @@ -38,6 +38,10 @@ impl Client {
             pub async fn upload(&self, req: Request) -> Result<Response> {
        -        let res = self.send(req).await?;
        +        let res = self.retry(req, 5).await?;
        +        metrics::counter!("retry_sent_total").increment(1);
                 res.error_for_status()
             }
        +    pub fn backoff_ms(attempt: u32) -> u64 {
        +        200u64.saturating_mul(1u64 << attempt.min(6)).min(15_000)
        +    }
         }
        diff --git a/tests/retry_bounds.rs b/tests/retry_bounds.rs
        new file mode 100644
        --- /dev/null
        +++ b/tests/retry_bounds.rs
        @@ -0,0 +1,6 @@
        +#[test]
        +fn backoff_caps_at_15s() {
        +    assert_eq!(backoff_ms(0), 200);
        +    assert_eq!(backoff_ms(10), 15_000);
        +}
        """

        let files = GitChanges.files(sampleDiff)
        let cpJSON = #"{"seq":1,"at_ms":\#(nowMs - 20 * minMs),"label":"Cap the upload retry queue with exponential backoff","before_revert":false,"files":["src/queue/retry.rs","tests/retry_bounds.rs"]}"#
        let checkpoints = [try! JSONDecoder().decode(CheckpointInfo.self, from: Data(cpJSON.utf8))]

        let revertPreviewObj: [String: Any] = [
            "session": harborLead.id,
            "seq": 1,
            "label": "Cap the upload retry queue with exponential backoff",
            "at_ms": nowMs - 20 * minMs,
            "diff": sampleDiff,
            "truncated": false,
            "later_turns": ["Run the workspace tests now."],
            "other_sessions": ["Jitter tests (Codex)"]
        ]
        let revertPreview = try! JSONDecoder().decode(
            RevertPreviewInfo.self,
            from: try! JSONSerialization.data(withJSONObject: revertPreviewObj)
        )

        let usageProvidersObj: [[String: Any]] = [
            [
                "id": "claude",
                "estimated": false,
                "observed_at_ms": nowMs - 2 * minMs,
                "plan_name": "Max 5x",
                "source": "oauth",
                "windows": [
                    [
                        "title": "5-hour",
                        "used_fraction": 0.42,
                        "resets_at_ms": nowMs + 165 * minMs,
                        "rolling": true,
                        "window_seconds": 18_000,
                        "pace": ["state": "on_track", "reserve": 0.12, "reserve_seconds": 2_160]
                    ],
                    [
                        "title": "Weekly",
                        "used_fraction": 0.68,
                        "resets_at_ms": nowMs + 2_880 * minMs,
                        "rolling": false,
                        "window_seconds": 604_800,
                        "pace": ["state": "ahead", "reserve": -0.09, "reserve_seconds": -54_432]
                    ]
                ]
            ],
            [
                "id": "codex",
                "estimated": false,
                "observed_at_ms": nowMs - 3 * minMs,
                "plan_name": "Pro",
                "source": "oauth",
                "windows": [
                    [
                        "title": "5-hour",
                        "used_fraction": 0.18,
                        "resets_at_ms": nowMs + 210 * minMs,
                        "rolling": true,
                        "window_seconds": 18_000,
                        "pace": ["state": "under", "reserve": 0.28, "reserve_seconds": 5_040]
                    ]
                ]
            ]
        ]
        let usageProviders = try! JSONDecoder().decode(
            [UsageProvider].self,
            from: try! JSONSerialization.data(withJSONObject: usageProvidersObj)
        )

        let fixtureRules: [Rule] = [
            Rule(
                scope: "",
                text: "Keep responses concise. Run the relevant unit tests before claiming a fix works.",
                updatedMs: nowMs - 1_440 * minMs
            ),
            Rule(
                scope: "/Users/me/work/harbor",
                text: "Never commit directly to main. Use bounded queues and record Prometheus counters for drops.",
                updatedMs: nowMs - 120 * minMs
            )
        ]

        let fixturePeople: [TeamPerson] = [
            TeamPerson(
                id: "person-alice",
                name: "Alice Chen",
                role: "owner",
                email: "alice@acme.dev",
                devices: [
                    TeamDevice(id: deviceId, name: "Alice’s iPhone"),
                    TeamDevice(id: "dev-1", name: "Alice’s Mac")
                ],
                workspaces: [
                    TeamMembership(id: "ws-harbor", name: "harbor", approver: true),
                    TeamMembership(id: "ws-beacon", name: "beacon", approver: true)
                ]
            ),
            TeamPerson(
                id: "person-sam",
                name: "Sam Patel",
                role: "member",
                email: "sam@acme.dev",
                devices: [TeamDevice(id: "dev-2", name: "Sam’s iPhone")],
                workspaces: [TeamMembership(id: "ws-harbor", name: "harbor", approver: false)]
            ),
            TeamPerson(
                id: "person-priya",
                name: "Priya Nair",
                role: "viewer",
                email: "priya@acme.dev",
                devices: [],
                workspaces: [TeamMembership(id: "ws-lighthouse", name: "lighthouse", approver: false)]
            )
        ]

        let fixtureAdminRequests: [AdminRequest] = [
            AdminRequest(
                id: "req-admin-1",
                change: .addPerson(name: "Jordan Lee", role: "member", email: "jordan@acme.dev"),
                status: .pending,
                requestedBy: "Alice Chen",
                requestedDevice: "Alice’s iPhone",
                createdMs: nowMs - 3 * minMs,
                decidedBy: nil,
                decidedMs: nil
            )
        ]

        let fixtureWorkspaces: [TeamWorkspace] = [
            TeamWorkspace(
                id: "ws-harbor",
                name: "harbor",
                path: "/Users/me/work/harbor",
                createdMs: nowMs - 86_400_000,
                people: [
                    TeamWorkspacePerson(id: "person-alice", name: "Alice Chen", role: "owner", approver: true),
                    TeamWorkspacePerson(id: "person-sam", name: "Sam Patel", role: "member", approver: false)
                ],
                allow: ["git status"],
                rules: [
                    WorkspaceApprovalRule(
                        id: "rule-1",
                        toolKind: "execute",
                        prefix: "cargo test",
                        level: .autoAllow,
                        allowShellChaining: false,
                        addedBy: "Alice Chen",
                        addedMs: nowMs - 7_200_000
                    ),
                    WorkspaceApprovalRule(
                        id: "rule-2",
                        toolKind: "execute",
                        prefix: "git commit",
                        level: .approver,
                        allowShellChaining: false,
                        addedBy: "Alice Chen",
                        addedMs: nowMs - 3_600_000
                    ),
                    WorkspaceApprovalRule(
                        id: "rule-3",
                        toolKind: "execute",
                        prefix: "rm -rf",
                        level: .deny,
                        allowShellChaining: false,
                        addedBy: "CLI",
                        addedMs: nowMs - 1_800_000
                    )
                ]
            ),
            TeamWorkspace(
                id: "ws-beacon",
                name: "beacon",
                path: "/Users/me/work/beacon",
                createdMs: nowMs - 86_400_000,
                people: [
                    TeamWorkspacePerson(id: "person-alice", name: "Alice Chen", role: "owner", approver: true)
                ],
                allow: [],
                rules: [
                    WorkspaceApprovalRule(
                        id: "rule-4",
                        toolKind: "edit",
                        prefix: nil,
                        level: .member,
                        allowShellChaining: false,
                        addedBy: "Alice Chen",
                        addedMs: nowMs - 900_000
                    )
                ]
            )
        ]

        conn.applyFixture(
            state: .connected,
            sessions: [
                harborLead,
                harborHelperCodex,
                harborHelperAgy,
                beaconWorking,
                beaconCodex,
                lighthouseAgy,
                lighthouseDone
            ],
            sessionsLoaded: true,
            timelines: [
                harborLead.id: harborEvents,
                beaconCodex.id: beaconEvents,
                harborHelperAgy.id: helperAgyEvents,
                harborHelperCodex.id: helperCodexEvents
            ],
            briefs: [harborLead.id: brief],
            digest: Digest(
                sinceMs: nowMs - 60 * minMs,
                items: [
                    DigestItem(
                        session: beaconCodex.id,
                        turns: 3,
                        edits: ["src/lan_pinner.rs", "tests/tls_rotation.rs"],
                        commands: 6,
                        lastAnswer: "Dual-pinning is wired in `LanPinner`; all 14 TLS tests pass.",
                        lastMs: nowMs - 6 * minMs
                    )
                ]
            ),
            changes: [
                harborLead.id: (branch: "feat/retry-backoff", files: files, truncated: false, ahead: 2)
            ],
            checkpoints: [
                harborLead.id: checkpoints
            ],
            revertPreview: [
                harborLead.id: revertPreview
            ],
            usage: usageProviders,
            rules: fixtureRules,
            teamModeSupported: true,
            isTeamOwner: true,
            teamPeople: fixturePeople,
            teamWorkspaces: fixtureWorkspaces,
            adminRequests: fixtureAdminRequests,
            decks: [fixtureDeck.summary],
            claims: [
                InboxClaim(
                    itemKind: .deck,
                    itemId: fixtureDeck.id,
                    claimedBy: "person-sam",
                    claimedByName: "Sam Patel",
                    claimedMs: nowMs - 8 * minMs,
                    handedBy: nil,
                    handedByName: nil,
                    notes: [
                        ClaimNote(
                            id: "note-deck-1",
                            authorId: "person-sam",
                            authorName: "Sam Patel",
                            text: "Reviewing the At488 channel spots now.",
                            createdMs: nowMs - 7 * minMs
                        )
                    ]
                ),
                InboxClaim(
                    itemKind: .session,
                    itemId: harborLead.id,
                    claimedBy: "person-sam",
                    claimedByName: "Sam Patel",
                    claimedMs: nowMs - 4 * minMs,
                    handedBy: "person-alice",
                    handedByName: "Alice Chen",
                    notes: [
                        ClaimNote(
                            id: "note-1",
                            authorId: "person-alice",
                            authorName: "Alice Chen",
                            text: "Double-check the retry ceiling before approving cargo test.",
                            createdMs: nowMs - 5 * minMs
                        ),
                        ClaimNote(
                            id: "note-2",
                            authorId: "person-sam",
                            authorName: "Sam Patel",
                            text: "On it — checking src/queue/retry.rs now.",
                            createdMs: nowMs - 3 * minMs
                        ),
                    ]
                )
            ]
        )
        return conn
    }

    /// Deterministic card-deck fixture matching docs/card-deck.md (40 items, 12 answered).
    static var fixtureDeck: DeckDetail {
        let channels = ["At488", "Cy3", "At647", "DAPI"]
        let samples = ["Biochain D", "Biochain D", "Tissue A3", "Biochain D"]
        let items: [DeckItem] = (0..<40).map { i in
            let answeredLabel: String? = i < 12 ? (i % 3 == 0 ? "false" : "real") : nil
            return DeckItem(
                n: i,
                id: String(format: "s-%04d", i + 1),
                caption: "\(channels[i % channels.count]) · \(samples[i % samples.count])",
                hasContext: i % 4 != 3,
                label: answeredLabel
            )
        }
        return DeckDetail(
            id: "01M9DECKBATCH12",
            title: "Batch 12",
            source: "Pictor",
            folder: "/Users/me/HagaViewer/phone_review/b12",
            state: .open,
            answered: 12,
            total: 40,
            createdMs: 1_765_117_000_000,
            labels: DeckLabels(right: "real", left: "false", up: "skip"),
            items: items
        )
    }

    /// Generates crisp 32x32 pixel-art fluorescence spot crops and context images in memory.
    static func fixtureDeckImages(for detail: DeckDetail) -> (crops: [Int: UIImage], contexts: [Int: UIImage]) {
        var crops: [Int: UIImage] = [:]
        var contexts: [Int: UIImage] = [:]
        for item in detail.items {
            crops[item.n] = makeSpotPixelImage(seed: item.n, isContext: false)
            if item.hasContext {
                contexts[item.n] = makeSpotPixelImage(seed: item.n, isContext: true)
            }
        }
        return (crops, contexts)
    }

    private static func makeSpotPixelImage(seed: Int, isContext: Bool) -> UIImage {
        let dim = 32
        var rgba = [UInt8](repeating: 0, count: dim * dim * 4)
        // Channel tint: At488 green, Cy3 warm amber, At647 magenta, DAPI blue.
        let palette: [(Double, Double, Double)] = [
            (0.20, 0.96, 0.45),
            (1.00, 0.68, 0.22),
            (0.95, 0.32, 0.85),
            (0.35, 0.65, 1.00),
        ]
        let (cr, cg, cb) = palette[seed % palette.count]

        // Deterministic spot center slightly offset from middle.
        let cx = 15.5 + Double((seed * 7) % 5 - 2) * 0.6
        let cy = 15.5 + Double((seed * 11) % 5 - 2) * 0.6
        let sigma = isContext ? 2.1 : (seed % 3 == 0 ? 4.4 : 2.9)

        for y in 0..<dim {
            for x in 0..<dim {
                // Deterministic pseudo-noise background.
                let h = UInt32(truncatingIfNeeded: (x &* 374761393) &+ (y &* 668265263) &+ (seed &* 1442695041))
                let mixed = (h ^ (h >> 13)) &* 1274126177
                let noise = Double(mixed & 0xFF) / 255.0 * 0.12 + 0.03

                let dx = Double(x) - cx
                let dy = Double(y) - cy
                let dist2 = dx * dx + dy * dy
                var intensity = noise + exp(-dist2 / (2.0 * sigma * sigma)) * 0.92

                if isContext {
                    // Add a couple of neighbouring spots + subtle cell boundary.
                    let n1 = pow(Double(x) - 7.0, 2) + pow(Double(y) - 9.0, 2)
                    let n2 = pow(Double(x) - 24.0, 2) + pow(Double(y) - 22.0, 2)
                    intensity += exp(-n1 / 6.0) * 0.65 + exp(-n2 / 7.0) * 0.55
                    let cellR = sqrt(pow(Double(x) - 16.0, 2) + pow(Double(y) - 16.0, 2))
                    if abs(cellR - 12.5) < 0.7 { intensity += 0.16 }
                }

                let clamped = min(max(intensity, 0), 1)
                let idx = (y * dim + x) * 4
                let r = UInt8(min(255, Int((clamped * cr + clamped * clamped * 0.35) * 255)))
                let g = UInt8(min(255, Int((clamped * cg + clamped * clamped * 0.35) * 255)))
                let b = UInt8(min(255, Int((clamped * cb + clamped * clamped * 0.35) * 255)))
                rgba[idx] = r
                rgba[idx + 1] = g
                rgba[idx + 2] = b
                rgba[idx + 3] = 255
            }
        }

        // In context view, draw a 1px white target reticle around the center spot.
        if isContext {
            for p in 11...20 {
                for (rx, ry) in [(p, 11), (p, 20), (11, p), (20, p)] {
                    let idx = (ry * dim + rx) * 4
                    rgba[idx] = 230
                    rgba[idx + 1] = 230
                    rgba[idx + 2] = 230
                    rgba[idx + 3] = 255
                }
            }
        }

        let colorSpace = CGColorSpaceCreateDeviceRGB()
        let bitmapInfo = CGBitmapInfo(rawValue: CGImageAlphaInfo.premultipliedLast.rawValue)
        guard let provider = CGDataProvider(data: Data(rgba) as CFData),
              let cg = CGImage(
                width: dim,
                height: dim,
                bitsPerComponent: 8,
                bitsPerPixel: 32,
                bytesPerRow: dim * 4,
                space: colorSpace,
                bitmapInfo: bitmapInfo,
                provider: provider,
                decode: nil,
                shouldInterpolate: false,
                intent: .defaultIntent
              ) else {
            return UIImage()
        }
        return UIImage(cgImage: cg)
    }

    private static func decodeSession(
        id: String,
        agent: String,
        cwd: String,
        name: String? = nil,
        title: String? = nil,
        status: String,
        createdMs: Int64,
        updatedMs: Int64,
        lastSeq: UInt64,
        helperOf: String? = nil,
        preview: String? = nil,
        activity: String? = nil
    ) -> SessionSummary {
        var obj: [String: Any] = [
            "id": id,
            "agent": agent,
            "native_id": "native-\(id)",
            "cwd": cwd,
            "shared": true,
            "status": status,
            "created_ms": createdMs,
            "updated_ms": updatedMs,
            "last_seq": lastSeq,
            "accepts_prompts": status != "done" && status != "error"
        ]
        if let name { obj["name"] = name }
        if let title { obj["title"] = title }
        if let helperOf { obj["helper_of"] = helperOf }
        if let preview { obj["preview"] = preview }
        if let activity { obj["activity"] = activity }
        let data = try! JSONSerialization.data(withJSONObject: obj)
        return try! JSONDecoder().decode(SessionSummary.self, from: data)
    }

    /// Deterministic Night runs fixture decoded from docs/night-runs.md JSON shapes:
    /// 1) evaluating confirm run (tonight view), 2) reported confirm run (morning verdict),
    /// 3) explore run with leads and dead ends (lab notebook).
    static let fixtureNights: [NightDetail] = {
        let evaluatingJSON = """
        {
          "id": "01JNIGHT001", "name": "faster-agent", "title": "Faster agent, not worse",
          "kind": "confirm", "folder": "/Users/me/work/harbor", "machine": "studio",
          "state": "evaluating",
          "plan_sha256": "9f2c8b14e7d0a312c8e14a", "locked_ms": 1765123200000,
          "start_at_ms": 1765126800000, "stop_at_ms": 1765175400000,
          "started_ms": 1765126805000, "finished_ms": null,
          "variants": [
            {"name": "baseline", "commit": "a1b2c3d", "state": "evaluating", "progress": 0.62,
             "tasks_done": 744, "tasks_total": 1200, "verdict": null, "disqualified": null},
            {"name": "B", "commit": "e4f5a6b", "state": "done", "progress": 1.0,
             "tasks_done": 1200, "tasks_total": 1200,
             "verdict": "better",
             "primary": {"metric": "seconds", "delta": -9.4, "ci_low": -11.0, "ci_high": -7.9, "relative": -0.23},
             "guardrails": [{"metric": "score", "delta": -0.004, "ci_low": -0.008, "ci_high": 0.001,
                             "margin": 0.01, "ok": true}],
             "disqualified": null},
            {"name": "C", "commit": "c7d8e9f", "state": "disqualified", "progress": 0.0,
             "tasks_done": 0, "tasks_total": 1200, "verdict": "disqualified",
             "disqualified": "changed eval/score.py"}
          ],
          "stages": [
            {"name": "build", "started_ms": 1765126805000, "finished_ms": 1765130000000},
            {"name": "evaluate", "started_ms": 1765130000000, "finished_ms": null},
            {"name": "analyse", "started_ms": null, "finished_ms": null}
          ],
          "flaky_tasks": 12, "holdout_tasks": 360,
          "report_result_id": null,
          "notebook": null,
          "plan_yaml": "kind: confirm\\ntitle: Faster agent, not worse\\nbaseline: main\\nvariants:\\n  - name: A\\n    ref: exp/cache-prompts\\n  - name: B\\n    ref: exp/smaller-model-for-tools\\n  - name: C\\n    brief: Batch the file reads.\\nevaluation:\\n  command: python eval/run.py --tasks {tasks} --out {out}\\n  tasks: eval/tasks.jsonl\\n  holdout: { fraction: 0.3, seed: 7 }\\n  repeats: 3\\nmetrics:\\n  primary: { name: seconds, better: lower }\\n  guardrails:\\n    - { name: score, better: higher, margin: 0.01 }\\nbudget:\\n  stop_at: \\"07:30\\"\\nstart_at: \\"18:00\\""
        }
        """

        let reportedJSON = """
        {
          "id": "01JNIGHT002", "name": "cache-prompt-confirm", "title": "Prompt cache & tool batching",
          "kind": "confirm", "folder": "/Users/me/work/harbor", "machine": "studio",
          "state": "reported",
          "plan_sha256": "4a91e02f1b7c88d0", "locked_ms": 1765036800000,
          "start_at_ms": 1765040400000, "stop_at_ms": 1765089000000,
          "started_ms": 1765040402000, "finished_ms": 1765081200000,
          "variants": [
            {"name": "baseline", "commit": "a1b2c3d", "state": "done", "progress": 1.0,
             "tasks_done": 1200, "tasks_total": 1200, "verdict": null, "disqualified": null},
            {"name": "B", "commit": "e4f5a6b", "state": "done", "progress": 1.0,
             "tasks_done": 1200, "tasks_total": 1200,
             "verdict": "better",
             "primary": {"metric": "seconds", "delta": -9.4, "ci_low": -11.0, "ci_high": -7.9, "relative": -0.23},
             "guardrails": [{"metric": "score", "delta": -0.004, "ci_low": -0.008, "ci_high": 0.001,
                             "margin": 0.01, "ok": true}],
             "disqualified": null},
            {"name": "A", "commit": "f9a1b2c", "state": "done", "progress": 1.0,
             "tasks_done": 1200, "tasks_total": 1200,
             "verdict": "not_better",
             "primary": {"metric": "seconds", "delta": -1.1, "ci_low": -2.8, "ci_high": 0.6, "relative": -0.03},
             "guardrails": [{"metric": "score", "delta": 0.001, "ci_low": -0.004, "ci_high": 0.006,
                             "margin": 0.01, "ok": true}],
             "disqualified": null},
            {"name": "C", "commit": "c7d8e9f", "state": "disqualified", "progress": 0.0,
             "tasks_done": 0, "tasks_total": 1200, "verdict": "disqualified",
             "disqualified": "changed eval/score.py"}
          ],
          "stages": [
            {"name": "build", "started_ms": 1765040402000, "finished_ms": 1765043600000},
            {"name": "evaluate", "started_ms": 1765043600000, "finished_ms": 1765079000000},
            {"name": "analyse", "started_ms": 1765079000000, "finished_ms": 1765081200000}
          ],
          "flaky_tasks": 12, "holdout_tasks": 360,
          "report_result_id": "res-night-report-002",
          "notebook": null,
          "plan_yaml": "kind: confirm\\ntitle: Prompt cache & tool batching\\nbaseline: main\\n"
        }
        """

        let exploreJSON = """
        {
          "id": "01JNIGHT003", "name": "explore-tool-loops", "title": "Explore faster tool loops",
          "kind": "explore", "folder": "/Users/me/work/beacon", "machine": "studio",
          "state": "reported",
          "plan_sha256": "7c04d9aa3312ef01", "locked_ms": 1764950400000,
          "start_at_ms": 1764954000000, "stop_at_ms": 1765002600000,
          "started_ms": 1764954010000, "finished_ms": 1764998000000,
          "variants": [],
          "stages": [
            {"name": "build", "started_ms": 1764954010000, "finished_ms": 1764995000000},
            {"name": "analyse", "started_ms": 1764995000000, "finished_ms": 1764998000000}
          ],
          "flaky_tasks": null, "holdout_tasks": null,
          "report_result_id": null,
          "notebook": {
            "leads": [
              {"title": "Cache tool schemas", "evidence": "Cut prompt tokens by 18% and trimmed median latency 4.2s across 24 sample tasks (exploratory).",
               "result_ids": ["res-lead-01", "res-lead-02"], "branch": "night/explore-tool-loops/lead-1"},
              {"title": "Batch consecutive file reads", "evidence": "Reduced round-trips from 6 to 2 on multi-file refactors (exploratory).",
               "result_ids": ["res-lead-03"], "branch": "night/explore-tool-loops/lead-2"}
            ],
            "dead_ends": [
              {"title": "Smaller model for edits", "why": "score dropped 6 points on multi-file diffs"},
              {"title": "Disable streaming parser", "why": "time-to-first-token regressed by 1.8s"}
            ]
          },
          "plan_yaml": "kind: explore\\ntitle: Explore faster tool loops\\ndirection: Find safe ways to cut tool-call latency without losing edit quality.\\nbudget:\\n  stop_at: \\"07:30\\"\\n  max_agent_usage: 60%"
        }
        """

        return [evaluatingJSON, reportedJSON, exploreJSON].map {
            try! NightsJSON.decoder.decode(NightDetail.self, from: Data($0.utf8))
        }
    }()
}

@MainActor
extension Machines {
    static func fixture(empty: Bool = false) -> Machines {
        Machines(fixture: [.fixture(empty: empty)])
    }
}
#endif
