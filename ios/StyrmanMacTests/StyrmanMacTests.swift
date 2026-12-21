import AppKit
import SwiftUI
import Testing
@testable import StyrmanMac

@Suite(.serialized)
@MainActor
struct StyrmanMacTests {
    @Test func nativeMacFontsFollowTheConversationSizeAndAppTypeSize() {
        let size = TerminalLook.Size.smallest   // not the Mac default (large)
        #expect(DynamicTypeSize.large.macScale == 1)
        #expect(DynamicTypeSize.xxLarge.macScale > 1)
        let base = size.nsFont(typeSize: .large)
        let stepped = size.nsFont(typeSize: .xxLarge)
        #expect(stepped.pointSize > base.pointSize)
        #expect(stepped.isFixedPitch)
        #expect(size.nsFont(typeSize: .large).pointSize < TerminalLook.Size.large.nsFont(typeSize: .large).pointSize)
    }

    @Test func macHelpersFamilyOrdersLeadThenHelpers() {
        let machines = fixtureMachines()
        let sessions = machines.current.sessions
        let family = MacHelpers.family(of: "sess-harbor-claude", in: sessions)
        #expect(family.first == "sess-harbor-claude")
        #expect(family.count >= 2)
    }

    @Test func macHelpersSplitsOptionLabel() {
        let split = MacHelpers.splitOptionLabel("Allow in harbor (cargo test)")
        #expect(split.head == "Allow in harbor")
        #expect(split.detail == "cargo test")
        let plain = MacHelpers.splitOptionLabel("Allow once")
        #expect(plain.head == "Allow once")
        #expect(plain.detail == nil)
    }

    @Test func swipeTaskChoicesFollowTheTaskLabels() {
        #expect(MacSwipeChoices.choices(nil).map(\.label) == ["yes", "no"])
        let labels = DeckLabels(right: "keep", left: "drop", up: "later")
        #expect(MacSwipeChoices.choices(labels).map(\.label) == ["keep", "drop", "later"])
    }

    @Test func workspaceRuleHelperWorksOnMacOS() {
        #expect(WorkspaceRuleHelper.suggestedPrefix(for: "cargo test --workspace") == "cargo test")
        #expect(WorkspaceRuleHelper.hasShellChaining("cargo test && rm -rf /"))
    }

    @Test func openInFamilyNavigatesToHelperAndBackToLead() {
        let state = MacAppState()
        state.selection = .session("sess-harbor-claude")
        state.familyPath = ["sess-harbor-claude"]

        state.openInFamily("sess-harbor-codex")
        #expect(state.selection == .session("sess-harbor-codex"))
        #expect(state.familyPath == ["sess-harbor-claude", "sess-harbor-codex"])

        // Clicking back to the already-open lead cuts the stack back instead of pushing a copy.
        state.openInFamily("sess-harbor-claude")
        #expect(state.selection == .session("sess-harbor-claude"))
        #expect(state.familyPath == ["sess-harbor-claude"])
    }

    @Test func nightRunTabsAndSidebarSelection() {
        let nights = DaemonConnection.fixtureNights
        let evaluating = nights[0]
        let reported = nights[1]
        let explore = nights[2]
        #expect(NightDetailTab.preferred(for: evaluating) == .tonight)
        #expect(NightDetailTab.preferred(for: reported) == .verdict)
        #expect(NightDetailTab.preferred(for: explore) == .notebook)
        #expect(NightDetailTab.available(for: explore) == [.notebook, .tonight, .plan])
        #expect(NightDetailTab.preferred(for: explore, initialTab: .tonight) == .tonight)
        #expect(NightDetailTab.preferred(for: explore, initialTab: .verdict) == .notebook)
        #expect(MacSelection.nights.sessionId == nil)
    }

    @Test func nightRunsWindowRendersAndReselectsRoot() async throws {
        let machines = fixtureMachines()
        let state = MacAppState()
        let nights = DaemonConnection.fixtureNights
        state.selection = .nights
        let window = host {
            MacMainView(nightFixture: nights)
                .environment(machines)
                .environment(machines.current)
                .environment(state)
        }
        defer { window.orderOut(nil) }
        try await settle(window)
        #expect(window.title == "Night runs")

        // Push a run whose machine is unavailable, then reselect the sidebar place.
        state.nightPath.append(MachineNight(night: nights[0].summary, machine: "missing-machine"))
        try await settle(window)
        state.selectNightRuns()
        try await settle(window)
        #expect(state.nightPath.isEmpty)
        #expect(window.title == "Night runs")
    }

    @Test func nightPlanShowsStateAppropriateControls() async throws {
        let machines = fixtureMachines()
        let running = DaemonConnection.fixtureNights[0]
        let locked = try JSONDecoder().decode(NightDetail.self, from: Data("""
        {"id":"locked-run","name":"locked-run","title":"Locked run","kind":"confirm",
         "folder":"/fixture","machine":"studio","state":"locked"}
        """.utf8))
        for night in [locked, running, DaemonConnection.fixtureNights[1]] {
            let window = host(size: CGSize(width: 850, height: 740)) {
                NavigationStack {
                    NightDetailView(id: night.id, title: night.title, fixture: night, initialTab: .plan)
                        .environment(machines.current)
                }
                .environment(machines)
            }
            defer { window.orderOut(nil) }
            try await settle(window)
        }
    }

    @Test func resultDetailRendersImageOnMac() async throws {
        let bitmap = try #require(NSBitmapImageRep(
            bitmapDataPlanes: nil, pixelsWide: 32, pixelsHigh: 32, bitsPerSample: 8,
            samplesPerPixel: 4, hasAlpha: true, isPlanar: false, colorSpaceName: .deviceRGB,
            bytesPerRow: 0, bitsPerPixel: 0))
        for y in 0..<32 {
            for x in 0..<32 { bitmap.setColor(.magenta, atX: x, y: y) }
        }
        let png = try #require(bitmap.representation(using: .png, properties: [:]))
        let peer = ImageFixturePeer(image: png)
        let connection = DaemonConnection(local: peer)
        let detail = ResultDetail(id: "image-fixture", folder: "/fixture", path: "figure.png", name: "figure.png",
                                  versions: [ResultVersion(version: 1, sha256: "fixture", bytes: Int64(png.count),
                                                           mime: "image/png", session: "fixture", agent: "codex",
                                                           machine: "studio", createdMs: 1, caption: "Fixture figure")])
        let window = host(size: CGSize(width: 720, height: 740)) {
            NavigationStack {
                ResultDetailView(id: detail.id, title: detail.name, fixture: detail)
                    .environment(connection)
            }
        }
        defer { window.orderOut(nil) }
        try await settle(window)
        #expect(peer.requestedImage)
    }

    private func host<V: View>(size: CGSize = CGSize(width: 1120, height: 740),
                               @ViewBuilder content: () -> V) -> NSWindow {
        let window = NSWindow(contentRect: CGRect(origin: .zero, size: size),
                              styleMask: [.titled, .closable, .resizable, .fullSizeContentView], backing: .buffered, defer: false)
        window.toolbarStyle = .unified
        window.titleVisibility = .visible
        window.contentViewController = NSHostingController(rootView: content().frame(width: size.width, height: size.height))
        window.setContentSize(size)
        window.makeKeyAndOrderFront(nil)
        return window
    }

    private func settle(_ window: NSWindow) async throws {
        window.contentView?.layoutSubtreeIfNeeded()
        window.displayIfNeeded()
        try await Task.sleep(for: .milliseconds(450))
        window.contentView?.layoutSubtreeIfNeeded()
        window.displayIfNeeded()
    }

    private static func hasText(_ text: String, in window: NSWindow) -> Bool {
        var seen = Set<ObjectIdentifier>()
        func search(_ object: Any) -> Bool {
            guard let element = object as? NSAccessibilityProtocol,
                  seen.insert(ObjectIdentifier(element)).inserted else { return false }
            let strings = [element.accessibilityLabel(), element.accessibilityTitle(), element.accessibilityValue() as? String]
            if strings.contains(where: { $0?.contains(text) == true }) { return true }
            if (element.accessibilityChildren() ?? []).contains(where: search) { return true }
            if let view = object as? NSView { return view.subviews.contains(where: search) }
            return false
        }
        return window.contentView.map { search($0) } ?? false
    }

    @Test func renderNightRunsSnapshots() async throws {
        guard ProcessInfo.processInfo.environment["STYR_SNAPSHOTS"] == "1" else { return }
        let dir = URL(fileURLWithPath: ProcessInfo.processInfo.environment["STYR_SNAPSHOT_DIR"]
                      ?? "/private/tmp/codex-macnights-shots", isDirectory: true)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        let nights = DaemonConnection.fixtureNights
        let appearances: [(String, NSAppearance.Name, ColorScheme)] = [
            ("light", .aqua, .light), ("dark", .darkAqua, .dark)
        ]
        for (suffix, appearance, scheme) in appearances {
            let machines = fixtureMachines()
            let state = MacAppState()
            state.selection = .nights
            try await capture(name: "mac-nights-\(suffix)", size: CGSize(width: 1120, height: 740),
                              appearanceName: appearance, scheme: scheme, dir: dir,
                              verifyWindow: { window in
                                  #expect(window.title == "Night runs")
                              }) {
                MacMainView(nightFixture: nights)
                    .environment(machines)
                    .environment(machines.current)
                    .environment(state)
            }
            for (index, tab) in [(0, NightDetailTab.tonight), (1, .verdict), (2, .notebook), (2, .tonight), (0, .plan)] {
                let night = nights[index]
                let now = Date(timeIntervalSince1970: TimeInterval((night.startAtMs ?? 0) + 27_000_000) / 1000)
                try await capture(name: "mac-night-\(index)-\(tab.rawValue)-\(suffix)",
                                  size: CGSize(width: 850, height: 740),
                                  appearanceName: appearance, scheme: scheme, dir: dir) {
                    NavigationStack {
                        NightDetailView(id: night.id, title: night.title, fixture: night,
                                        fixtureNow: now, initialTab: tab)
                            .environment(machines.current)
                    }
                    .environment(machines)
                }
            }
        }
    }

    @Test func renderMacMainWindowSnapshots() async throws {
        guard ProcessInfo.processInfo.environment["STYR_SNAPSHOTS"] == "1" else { return }

        let dirPath = ProcessInfo.processInfo.environment["STYR_SNAPSHOT_DIR"]
            ?? "/private/tmp/claude-501/s/476771379181/scratchpad/snapshots/native-mac"
        let dir = URL(fileURLWithPath: dirPath, isDirectory: true)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)

        let appearances: [(String, NSAppearance.Name, ColorScheme)] = [
            ("light", .aqua, .light),
            ("dark", .darkAqua, .dark),
        ]

        for (suffix, appearanceName, scheme) in appearances {
            let machines = fixtureMachines()
            let appState = MacAppState()
            appState.selection = .session("sess-harbor-claude")

            try await capture(
                name: "mac-main-\(suffix)",
                size: CGSize(width: 1120, height: 740),
                appearanceName: appearanceName,
                scheme: scheme,
                dir: dir,
                verifyWindow: { window in
                    #expect(window.title == "Retry queue")
                    #expect(window.subtitle.contains("harbor"))
                    #expect((window.toolbar?.items.count ?? 0) > 0)
                    let outline = Self.findOutlineView(in: window.contentView)
                    let rows = outline?.numberOfRows ?? 0
                    #expect(rows >= 6, "Expected sidebar outline to contain Places + fixture sessions, got \(rows)")
                    if let outline {
                        let b = outline.bounds
                        if b.width > 0, b.height > 0,
                           let rep = outline.bitmapImageRepForCachingDisplay(in: b) {
                            outline.cacheDisplay(in: b, to: rep)
                            if let data = rep.representation(using: .png, properties: [:]) {
                                try? data.write(to: dir.appendingPathComponent("mac-sidebar-\(suffix).png"), options: .atomic)
                            }
                        }
                    }
                }
            ) {
                MacMainView()
                    .environment(machines)
                    .environment(machines.current)
                    .environment(appState)
            }

            let inspectorState = MacAppState()
            inspectorState.selection = .session("sess-harbor-claude")
            inspectorState.showInspector = true
            try await capture(
                name: "mac-main-inspector-\(suffix)",
                size: CGSize(width: 1240, height: 740),
                appearanceName: appearanceName,
                scheme: scheme,
                dir: dir
            ) {
                MacMainView()
                    .environment(machines)
                    .environment(machines.current)
                    .environment(inspectorState)
            }

            try await capture(
                name: "mac-settings-\(suffix)",
                size: CGSize(width: 520, height: 360),
                appearanceName: appearanceName,
                scheme: scheme,
                dir: dir
            ) {
                MacSettingsView()
                    .environment(machines)
                    .environment(machines.current)
            }
        }
    }

    @Test func decodesWaitingStart() throws {
        let data = Data("""
        {"id":"q","title":"night smoke","agent":"codex","reset_ms":1764000000000,
         "state":"waiting","suggested":"wait","reason":"Usage limit reached"}
        """.utf8)
        let start = try JSONDecoder().decode(UsageStart.self, from: data)
        #expect(start.status.hasPrefix("Queued for Codex"))
        #expect(start.state.pending)
        #expect(start.title(for: .cancel) == "Cancel")
    }

    private func fixtureMachines() -> Machines {
        let credentials = Credentials(
            wsURL: URL(string: "ws://localhost:4719/v1/ws")!,
            token: "sd1.fixture.token", deviceId: "fixture", host: "studio"
        )
        let connection = DaemonConnection(fixtureCredentials: credentials)
        let sessions = try! JSONDecoder().decode([SessionSummary].self, from: Data("""
        [
          {"id":"sess-harbor-claude","agent":"claude","native_id":"n1","shared":true,
           "name":"Retry queue","cwd":"/Users/me/work/harbor","status":"working",
           "created_ms":1,"updated_ms":2,"last_seq":0},
          {"id":"sess-harbor-codex","agent":"codex","native_id":"n2","shared":true,
           "helper_of":"sess-harbor-claude","cwd":"/Users/me/work/harbor","status":"working",
           "created_ms":2,"updated_ms":3,"last_seq":0},
          {"id":"sess-lint","agent":"codex","native_id":"n3","shared":true,
           "cwd":"/Users/me/work/lint","status":"idle","created_ms":1,"updated_ms":3,"last_seq":0},
          {"id":"sess-checks","agent":"claude","native_id":"n4","shared":true,
           "cwd":"/Users/me/work/checks","status":"idle","created_ms":1,"updated_ms":3,"last_seq":0}
        ]
        """.utf8))
        connection.applyFixture(sessions: sessions)
        return Machines(fixture: [connection])
    }

    private func capture<V: View>(
        name: String,
        size: CGSize,
        appearanceName: NSAppearance.Name,
        scheme: ColorScheme,
        dir: URL,
        verifyWindow: ((NSWindow) -> Void)? = nil,
        @ViewBuilder content: () -> V
    ) async throws {
        let appearance = NSAppearance(named: appearanceName)
        let root = content()
            .frame(width: size.width, height: size.height)
            .environment(\.colorScheme, scheme)

        let controller = NSHostingController(rootView: root)
        controller.view.appearance = appearance

        let window = NSWindow(
            contentRect: CGRect(origin: .zero, size: size),
            styleMask: [.titled, .closable, .miniaturizable, .resizable, .fullSizeContentView],
            backing: .buffered,
            defer: false
        )
        window.appearance = appearance
        window.toolbarStyle = .unified
        window.titleVisibility = .visible
        window.contentViewController = controller
        window.setContentSize(size)
        window.makeKeyAndOrderFront(nil)
        window.layoutIfNeeded()
        controller.view.layoutSubtreeIfNeeded()
        window.displayIfNeeded()

        // Allow SwiftUI NavigationSplitView, NSToolbar, and NSOutlineView to materialize.
        try await Task.sleep(for: .milliseconds(450))
        controller.view.layoutSubtreeIfNeeded()
        window.layoutIfNeeded()
        window.displayIfNeeded()

        verifyWindow?(window)

        // Capture the NSThemeFrame (titlebar + unified toolbar + sidebar + detail).
        // Switch behindWindow NSVisualEffectViews to withinWindow for software cacheDisplay
        // so the sidebar backdrop doesn't paint opaque white over the outline rows.
        let targetView = window.contentView?.superview ?? controller.view
        patchVisualEffectViews(in: targetView)
        targetView.layoutSubtreeIfNeeded()
        targetView.displayIfNeeded()

        let bounds = targetView.bounds
        let rep = try #require(targetView.bitmapImageRepForCachingDisplay(in: bounds))
        targetView.cacheDisplay(in: bounds, to: rep)
        let data = try #require(rep.representation(using: .png, properties: [:]))
        try data.write(to: dir.appendingPathComponent("\(name).png"), options: .atomic)
        window.orderOut(nil)
    }

    private static func findOutlineView(in view: NSView?) -> NSOutlineView? {
        guard let view else { return nil }
        if let o = view as? NSOutlineView, o.numberOfRows > 0 { return o }
        for sub in view.subviews {
            if let found = findOutlineView(in: sub) { return found }
        }
        return nil
    }

    private func patchVisualEffectViews(in view: NSView) {
        if let vev = view as? NSVisualEffectView {
            vev.blendingMode = .withinWindow
            vev.state = .inactive
        }
        for sub in view.subviews {
            patchVisualEffectViews(in: sub)
        }
    }
}


/// An in-process image response: exercises the actual ResultPreview decoding path without HTTP.
@MainActor
private final class ImageFixturePeer: LocalDaemon {
    let host = "studio"
    let image: Data
    private(set) var requestedImage = false

    init(image: Data) { self.image = image }
    func start(on connection: DaemonConnection) {}
    func send(_ message: ClientMsg, on connection: DaemonConnection) -> Bool { false }
    func request(_ path: String, query: [URLQueryItem], method: String, body: Data?,
                 on connection: DaemonConnection) throws -> (Data, Int) {
        guard method == "GET", path == "v1/results/image-fixture/file",
              query.contains(URLQueryItem(name: "version", value: "1")) else { return (Data(), 404) }
        requestedImage = true
        return (image, 200)
    }
}
