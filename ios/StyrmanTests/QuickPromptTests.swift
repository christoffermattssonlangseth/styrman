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

    func testSendsDefaultWhenStoredIsEmpty() {
        XCTAssertEqual(QuickPrompt.text(""), "All good?")
        XCTAssertEqual(QuickPrompt.text("Go on"), "Go on")
    }
}
