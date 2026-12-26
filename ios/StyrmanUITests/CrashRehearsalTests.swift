import XCTest

/// The crash rehearsal (`ios/scripts/crash-rehearsal.sh`, run by install-ios.sh before
/// any install; not in project.yml, the script adds the UI test target). The app pairs
/// with the fake daemon in chaos mode (`styr-chaos-daemon`: a big recorded session
/// streaming fast, dropped connections, catch-up, sessions deleted mid-stream), then
/// for a few minutes this goes from root to root (Inbox, Work list, Work detail, a
/// session, Settings, the Lead row) and taps at random, opening the sheets, popovers
/// and menus there. A crash fails the test; the app's own hang watch
/// (`STYR_HANG_WATCH`) turns a main thread stuck over 2 s into a crash.
///
/// Everything random comes from one seed, printed first as `REHEARSAL seed=N`:
/// `STYR_REHEARSAL_SEED=N` replays the run. Other settings: `STYR_AUTOPAIR` (the
/// pairing link), `STYR_REHEARSAL_SECONDS` (default 180).
@MainActor
final class CrashRehearsalTests: XCTestCase {
    /// Labels never tapped: they would unpair, delete or end things, or leave the app.
    static let avoided = ["unpair", "forget", "delete", "revoke", "sign out", "remove", "stop all",
                          "end session", "erase", "reset", "quit", "leave", "add mac", "pair",
                          "open in", "share", "copy link", "safari"]

    struct Rng {
        var state: UInt64
        mutating func next() -> UInt64 {
            state &+= 0x9E37_79B9_7F4A_7C15
            var z = state
            z = (z ^ (z >> 30)) &* 0xBF58_476D_1CE4_E5B9
            z = (z ^ (z >> 27)) &* 0x94D0_49BB_1331_11EB
            return z ^ (z >> 31)
        }
        mutating func below(_ n: Int) -> Int { n <= 0 ? 0 : Int(next() % UInt64(n)) }
    }

    enum Root: CaseIterable { case inbox, workList, workDetail, session, settings, lead }

    private var app: XCUIApplication!
    private var rng = Rng(state: 1)
    private var log: [String] = []

    func testRandomTapsWhileTheStreamMisbehaves() throws {
        let env = ProcessInfo.processInfo.environment
        let seed = env["STYR_REHEARSAL_SEED"].flatMap(UInt64.init) ?? UInt64.random(in: 1...999_999_999)
        let seconds = env["STYR_REHEARSAL_SECONDS"].flatMap(Double.init) ?? 180
        print("REHEARSAL seed=\(seed)")
        rng = Rng(state: seed)
        guard let link = env["STYR_AUTOPAIR"], !link.isEmpty else {
            throw XCTSkip("STYR_AUTOPAIR (the chaos daemon's pairing link) is not set")
        }
        app = XCUIApplication()
        app.launchEnvironment = ["STYR_AUTOPAIR": link, "STYR_NO_PUSH": "1", "STYR_NO_BANNER": "1",
                                 "STYR_HANG_WATCH": env["STYR_HANG_WATCH"] ?? "2"]
        app.launch()
        // Paired once the chaos sessions are listed.
        let chaos = app.descendants(matching: .any).matching(NSPredicate(format: "label CONTAINS[c] 'probe'"))
        _ = chaos.firstMatch.waitForExistence(timeout: 30)

        let end = Date().addingTimeInterval(seconds)
        var step = 0
        while Date() < end {
            step += 1
            switch rng.below(10) {
            case 0, 1: go(to: Root.allCases[rng.below(Root.allCases.count)])
            case 2: back()
            case 3: scroll()
            default: tapSomething()
            }
            guard alive(step: step, seed: seed) else { return }
        }
        print("REHEARSAL done seed=\(seed) steps=\(step)")
    }

    private func note(_ what: String) {
        log.append(what)
        if log.count > 40 { log.removeFirst() }
    }

    /// False (and the test failed) if the app is gone.
    private func alive(step: Int, seed: UInt64) -> Bool {
        if app.state == .runningForeground { return true }
        if app.state == .runningBackground {
            // Something opened another app or the home screen: come back.
            note("app went to the background; activating")
            app.activate()
            if app.wait(for: .runningForeground, timeout: 5) { return true }
        }
        XCTFail("REHEARSAL CRASH seed=\(seed) at step \(step) (state \(app.state.rawValue)). Last steps:\n"
                + log.joined(separator: "\n"))
        return false
    }

    private func first(_ query: XCUIElementQuery, label: String) -> XCUIElement? {
        let match = query.matching(NSPredicate(format: "label BEGINSWITH[c] %@", label)).firstMatch
        return match.exists ? match : nil
    }

    private func go(to root: Root) {
        note("root \(root)")
        // Close whatever is open first, then go from the list.
        for _ in 0..<3 { back() }
        switch root {
        case .inbox:
            first(app.buttons, label: "Inbox")?.tap()
        case .workList:
            tapIfThere(app.buttons["work-row"].firstMatch)
        case .workDetail:
            tapIfThere(app.buttons["work-row"].firstMatch)
            tapIfThere(pick(app.buttons.matching(identifier: "work-list-row")))
        case .session:
            tapIfThere(pick(app.descendants(matching: .any)
                .matching(NSPredicate(format: "label CONTAINS[c] 'probe' OR label CONTAINS[c] 'turn'"))))
        case .settings:
            if let settings = first(app.buttons, label: "Settings") { settings.tap() }
            else if let more = first(app.buttons, label: "More") {
                more.tap()
                first(app.buttons, label: "Settings")?.tap()
            }
        case .lead:
            tapIfThere(app.descendants(matching: .any)["lead-row"].firstMatch)
        }
    }

    private func pick(_ query: XCUIElementQuery) -> XCUIElement {
        let count = min(query.count, 12)
        return count == 0 ? query.firstMatch : query.element(boundBy: rng.below(count))
    }

    private func tapIfThere(_ element: XCUIElement) {
        if element.waitForExistence(timeout: 2), element.isHittable { element.tap() }
    }

    /// Close a sheet, popover or menu, or go back one screen.
    private func back() {
        note("back")
        let bars = app.navigationBars
        if let close = first(app.buttons, label: "Close") ?? first(app.buttons, label: "Done")
            ?? first(app.buttons, label: "Cancel"), close.isHittable {
            close.tap()
        } else if bars.count > 0, bars.firstMatch.buttons.count > 0, bars.firstMatch.buttons.firstMatch.isHittable,
                  !avoid(bars.firstMatch.buttons.firstMatch.label) {
            bars.firstMatch.buttons.firstMatch.tap()
        } else {
            // A popover or menu closes on a tap outside it.
            app.coordinate(withNormalizedOffset: CGVector(dx: 0.5, dy: 0.04)).tap()
        }
    }

    private func scroll() {
        note("scroll")
        let window = app.windows.firstMatch
        if rng.below(2) == 0 { window.swipeUp(velocity: .fast) } else { window.swipeDown(velocity: .fast) }
    }

    private func avoid(_ label: String) -> Bool {
        let l = label.lowercased()
        return Self.avoided.contains { l.contains($0) }
    }

    /// Tap one control on screen, picked at random from one snapshot of the window.
    private func tapSomething() {
        guard let snapshot = try? app.snapshot() else { return }
        let screen = app.windows.firstMatch.frame
        var found: [(label: String, frame: CGRect)] = []
        func walk(_ s: XCUIElementSnapshot) {
            switch s.elementType {
            case .button, .cell, .menuItem, .switch, .segmentedControl, .tab, .link, .disclosureTriangle,
                 .popUpButton, .menuButton, .toggle:
                if s.isEnabled, s.frame.width > 4, s.frame.height > 4, screen.intersects(s.frame),
                   !avoid(s.label), !avoid(s.identifier) {
                    found.append((s.label.isEmpty ? s.identifier : s.label, s.frame))
                }
            default: break
            }
            for child in s.children { walk(child) }
        }
        walk(snapshot)
        guard !found.isEmpty else { back(); return }
        let target = found[rng.below(found.count)]
        note("tap \"\(target.label.prefix(60))\"")
        let origin = app.coordinate(withNormalizedOffset: .zero)
        origin.withOffset(CGVector(dx: target.frame.midX, dy: target.frame.midY)).tap()
    }
}
