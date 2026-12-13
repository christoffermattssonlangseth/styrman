import XCTest
@testable import Styrman

final class QuickPromptTests: XCTestCase {
    func testDefaultsAndKey() {
        XCTAssertEqual(QuickPrompt.key, "quickPrompt")
        XCTAssertEqual(QuickPrompt.defaultValue, "All good?")
    }

    func testEmptyEditKeepsOldValue() {
        XCTAssertEqual(QuickPrompt.edited("", keeping: "Status?"), "Status?")
        XCTAssertEqual(QuickPrompt.edited("  \n ", keeping: "Status?"), "Status?")
    }

    func testEditIsTrimmed() {
        XCTAssertEqual(QuickPrompt.edited("  Continue \n", keeping: "x"), "Continue")
    }

    func testFirstPromptIsWhatATapSends() {
        XCTAssertEqual(QuickPrompt.list(stored: "", legacy: nil).first, "All good?")
        XCTAssertEqual(QuickPrompt.list(stored: QuickPrompt.encode(["Go on", "B"]), legacy: nil).first, "Go on")
    }

    func testListDefaultsAndMigration() {
        XCTAssertEqual(QuickPrompt.listKey, "quickPrompts")
        XCTAssertEqual(QuickPrompt.list(stored: "", legacy: nil), QuickPrompt.defaults)
        XCTAssertEqual(QuickPrompt.list(stored: "", legacy: "All good?"), QuickPrompt.defaults)
        XCTAssertEqual(QuickPrompt.list(stored: "", legacy: "Status?"), ["Status?"] + QuickPrompt.defaults)
        XCTAssertEqual(QuickPrompt.list(stored: "", legacy: "Continue"), ["Continue", "All good?", "Summarize where you are"])
    }

    func testStoredListWinsOverLegacy() {
        let json = QuickPrompt.encode(["A", "B"])
        XCTAssertEqual(QuickPrompt.list(stored: json, legacy: "Status?"), ["A", "B"])
    }

    func testAddTrimsAndDedupes() {
        var l = ["A"]
        l = QuickPrompt.adding("  B \n", to: l)
        l = QuickPrompt.adding("B", to: l)
        l = QuickPrompt.adding("   ", to: l)
        XCTAssertEqual(l, ["A", "B"])
        XCTAssertEqual(QuickPrompt.cleaned([" A ", "A", "", "B"]), ["A", "B"])
    }

    func testNeverEmpty() {
        XCTAssertEqual(QuickPrompt.cleaned([]), QuickPrompt.defaults)
        XCTAssertEqual(QuickPrompt.cleaned([" ", ""]), QuickPrompt.defaults)
        XCTAssertEqual(QuickPrompt.list(stored: "[]", legacy: nil), QuickPrompt.defaults)
        XCTAssertEqual(QuickPrompt.list(stored: QuickPrompt.encode([]), legacy: nil), QuickPrompt.defaults)
    }
}
