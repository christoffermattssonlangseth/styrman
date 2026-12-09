import XCTest
@testable import Styrman

final class FamilyHostTests: XCTestCase {
    func testToTheRightComesInFromTheRight() {
        XCTAssertEqual(FamilyHost.edge(from: 1, to: 2), .trailing)
        XCTAssertEqual(FamilyHost.edge(from: 0, to: 3), .trailing)
    }

    func testBackToTheLeftComesInFromTheLeft() {
        XCTAssertEqual(FamilyHost.edge(from: 2, to: 1), .leading)
        XCTAssertEqual(FamilyHost.edge(from: 3, to: 0), .leading)
    }
}
