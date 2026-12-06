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

        // 10. Mac split (real NavigationSplitView at 1100x760 with lead session open)
        try await capture("mac-split", size: Self.macSize) {
            let splitMachines = Machines.fixture()
            splitMachines.requestedSession = Self.leadSessionId
            return SessionListView()
                .environment(splitMachines)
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
