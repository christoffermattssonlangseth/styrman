import SwiftUI
import XCTest
@testable import Styrman

/// The text sizes chosen in Settings reach every screen, not only the main conversation.
@MainActor
final class TextSizeEverywhereTests: XCTestCase {
    private final class Seen {
        var terminal: TerminalLook.Size?
        var type: DynamicTypeSize?
        var sizing: TextSizing?
        var appeared = false
    }

    private struct Probe: View {
        let seen: Seen
        @Environment(\.terminalTextSize) private var terminal
        @Environment(\.dynamicTypeSize) private var type
        @Environment(\.textSizing) private var sizing
        var body: some View {
            seen.terminal = terminal
            seen.type = type
            seen.sizing = sizing
            seen.appeared = true
            return Color.clear
        }
    }

    /// A conversation size that is the default on neither platform (small on the phone, large on the Mac).
    private let chosen = TerminalLook.Size.smallest
    private let step = AppTextSize.largest

    private func host<V: View>(_ view: V) -> UIWindow {
        let host = UIHostingController(rootView: view)
        let window = UIWindow(frame: CGRect(x: 0, y: 0, width: 320, height: 480))
        window.rootViewController = host
        window.makeKeyAndVisible()
        host.view.layoutIfNeeded()
        return window
    }

    private func spin(until done: () -> Bool, seconds: TimeInterval = 4) {
        let end = Date().addingTimeInterval(seconds)
        while !done(), Date() < end { RunLoop.main.run(until: Date().addingTimeInterval(0.05)) }
    }

    private func withSettings(_ body: () -> Void) {
        let d = UserDefaults.standard
        let keys = [TerminalLook.sizeKey, AppTextSize.key]
        let old = keys.map { d.object(forKey: $0) }
        d.set(chosen.rawValue, forKey: TerminalLook.sizeKey)
        d.set(step.rawValue, forKey: AppTextSize.key)
        defer { for (k, v) in zip(keys, old) { if let v { d.set(v, forKey: k) } else { d.removeObject(forKey: k) } } }
        body()
    }

    /// The app's step on top of a pinned base size; never the base itself.
    private var expectedType: DynamicTypeSize {
        AppTheme.typeSize(.large, code: Theme.selected.isCode, phone: AppTheme.isPhone, step: step.rawValue)
    }

    func testTheChosenSizesAreNotTheDefaults() {
        XCTAssertNotEqual(chosen, TerminalLook.Size.standard)
        XCTAssertNotEqual(expectedType, .large)
    }

    /// Anything under the root (a helper's conversation, Settings, Inbox) gets the chosen sizes.
    func testViewUnderTheRootGetsTheChosenSizes() {
        withSettings {
            let seen = Seen()
            let window = host(Probe(seen: seen).appThemeAppearance().environment(\.dynamicTypeSize, .large))
            spin { seen.appeared }
            withExtendedLifetime(window) {}
            XCTAssertEqual(seen.terminal, chosen)
            XCTAssertEqual(seen.type, expectedType)
            XCTAssertEqual(seen.sizing, TextSizing(type: expectedType, terminal: chosen))
        }
    }

    /// A real shared sheet opened from the themed root shows its content at the same sizes,
    /// once (not stepped twice).
    func testSharedSheetFromTheThemedRootGetsTheSameSizes() {
        withSettings {
            let seen = Seen()
            struct Root: View {
                let seen: Seen
                @State private var open = true
                var body: some View {
                    Color.clear.waitingSheet(isPresented: $open, waitingBar: false) { Probe(seen: seen) }
                }
            }
            let window = host(Root(seen: seen).appThemeAppearance().environment(\.dynamicTypeSize, .large))
            spin { seen.appeared }
            withExtendedLifetime(window) {}
            XCTAssertTrue(seen.appeared, "the sheet never opened")
            XCTAssertEqual(seen.terminal, chosen)
            XCTAssertEqual(seen.type, expectedType)
        }
    }

    /// What a presenter carries wins over whatever the presented host inherited.
    func testCarriedSizesReplaceWhatTheHostDidNotInherit() {
        let seen = Seen()
        let sizing = TextSizing(type: .xxLarge, terminal: .medium)
        let window = host(Probe(seen: seen).carryingTextSize(sizing).environment(\.dynamicTypeSize, .small))
        spin { seen.appeared }
        withExtendedLifetime(window) {}
        XCTAssertEqual(seen.type, .xxLarge)
        XCTAssertEqual(seen.terminal, .medium)
    }

    /// The native text path (selectable replies, the Catalyst composer) uses the chosen
    /// conversation size at the app's type size, keeping the monospaced design.
    func testNativeFontsFollowTheChosenSizeAndTheAppTypeSize() {
        let large = chosen.uiFont(typeSize: .large).pointSize
        let stepped = chosen.uiFont(typeSize: expectedType).pointSize
        XCTAssertGreaterThan(stepped, large)
        let rendered = SelectableText.render(AttributedString("hi"), terminalSize: chosen, typeSize: expectedType)
        let font = rendered.attribute(.font, at: 0, effectiveRange: nil) as? UIFont
        XCTAssertEqual(font?.pointSize, stepped)
        XCTAssertTrue(font?.fontName.localizedCaseInsensitiveContains("mono") ?? false, font?.fontName ?? "no font")
        XCTAssertGreaterThan(UIFont.preferredFont(forTextStyle: .body, compatibleWith: UITraitCollection(preferredContentSizeCategory: UIContentSizeCategory(expectedType))).pointSize,
                             UIFont.preferredFont(forTextStyle: .body, compatibleWith: UITraitCollection(preferredContentSizeCategory: .large)).pointSize)
    }
}
