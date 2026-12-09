import XCTest
@testable import Styrman

final class HiddenDecksTests: XCTestCase {
    func testHideShowAndPrune() {
        var raw = ""
        raw = HiddenDecks.adding("b", to: raw)
        raw = HiddenDecks.adding("a", to: raw)
        raw = HiddenDecks.adding("a", to: raw)
        XCTAssertEqual(HiddenDecks.ids(raw), ["a", "b"])
        raw = HiddenDecks.removing("a", from: raw)
        XCTAssertEqual(HiddenDecks.ids(raw), ["b"])
        XCTAssertEqual(HiddenDecks.ids(HiddenDecks.pruned("a\nb", known: ["b", "c"])), ["b"])
        XCTAssertTrue(HiddenDecks.ids("").isEmpty)
    }
}
