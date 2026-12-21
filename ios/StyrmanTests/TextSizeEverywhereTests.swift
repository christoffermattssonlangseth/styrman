import SwiftUI
import XCTest
@testable import Styrman

/// The text sizes chosen in Settings reach every screen, not only the main conversation.
@MainActor
final class TextSizeEverywhereTests: XCTestCase {
    private final class Seen {
        var terminal: TerminalLook.Size?
        var type: DynamicTypeSize?
    }

    private struct Probe: View {
        let seen: Seen
        @Environment(\.terminalTextSize) private var terminal
        @Environment(\.dynamicTypeSize) private var type
        var body: some View {
            seen.terminal = terminal
            seen.type = type
            return Color.clear
        }
    }

    private func render<V: View>(_ view: V) {
        #if canImport(UIKit)
        let host = UIHostingController(rootView: view)
        host.view.frame = CGRect(x: 0, y: 0, width: 200, height: 200)
        let window = UIWindow(frame: host.view.frame)
        window.rootViewController = host
        window.makeKeyAndVisible()
        host.view.layoutIfNeeded()
        #endif
    }

    private func withSettings(terminal: TerminalLook.Size, app: AppTextSize, _ body: () -> Void) {
        let d = UserDefaults.standard
        let oldT = d.object(forKey: TerminalLook.sizeKey), oldA = d.object(forKey: AppTextSize.key)
        d.set(terminal.rawValue, forKey: TerminalLook.sizeKey)
        d.set(app.rawValue, forKey: AppTextSize.key)
        defer {
            d.set(oldT, forKey: TerminalLook.sizeKey)
            d.set(oldA, forKey: AppTextSize.key)
        }
        body()
    }

    /// A helper's conversation (or anything outside the main one) gets the same size.
    func testAnyViewUnderTheRootGetsTheChosenConversationSize() {
        withSettings(terminal: .large, app: .standard) {
            let seen = Seen()
            render(Probe(seen: seen).conversationTextSize())
            XCTAssertEqual(seen.terminal, .large)
            let other = Seen()
            render(Probe(seen: other).appThemeAppearance())
            XCTAssertEqual(other.terminal, .large)
        }
    }

    /// A sheet that re-applies the appearance gets the app's text size, once, not twice.
    func testSheetGetsTheAppTextSizeOnceWhetherOrNotItInherited() {
        withSettings(terminal: .small, app: .larger) {
            let once = Seen(), twice = Seen()
            render(Probe(seen: once).appThemeAppearance())
            render(Probe(seen: twice).appThemeAppearance().appThemeAppearance())
            XCTAssertNotNil(once.type)
            XCTAssertEqual(once.type, twice.type)
            let plain = Seen()
            render(Probe(seen: plain))
            if let base = plain.type, let stepped = once.type {
                XCTAssertEqual(stepped, AppTheme.typeSize(base, code: Theme.selected.isCode,
                                                          phone: AppTheme.isPhone, step: 1))
            }
        }
    }
}
