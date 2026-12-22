import XCTest

/// Tap test for the session list's Work row on the demo app (not in project.yml:
/// run it with the lead's uitest harness, `UITEST=WorkListTapTests`). Opens the
/// Work row, checks the list's order, and opens a feature's progress.
final class WorkListTapTests: XCTestCase {
    func testFeatureShowsTheOutlineAndProgressNoteOnce() throws {
        let app = XCUIApplication()
        app.launchEnvironment = ["STYR_DEMO": "1", "STYR_DEMO_WORK": "1", "STYR_NO_PUSH": "1", "STYR_NO_BANNER": "1"]
        app.launch()
        let row = app.buttons["work-row"].firstMatch
        XCTAssertTrue(row.waitForExistence(timeout: 10))
        row.tap()
        let feature = app.buttons.matching(identifier: "work-list-row")
            .matching(NSPredicate(format: "label CONTAINS 'Cap upload retries at five'")).firstMatch
        XCTAssertTrue(feature.waitForExistence(timeout: 5))
        feature.tap()

        let outline = app.descendants(matching: .any).matching(identifier: "work-outline").firstMatch
        XCTAssertTrue(outline.waitForExistence(timeout: 5))
        XCTAssertTrue(outline.label.contains("Limit uploads to five retries"), outline.label)
        XCTAssertTrue(outline.label.contains("Verify the delay bounds"), outline.label)
        XCTAssertTrue(outline.label.contains("Done so far: Codex is testing the delay bounds"), outline.label)
        XCTAssertFalse(app.staticTexts["Codex is testing the delay bounds"].exists)
    }

    func testWorkRowOpensTheListAndAnItem() throws {
        let app = XCUIApplication()
        app.launchEnvironment = ["STYR_DEMO": "1", "STYR_DEMO_WORK": "1", "STYR_NO_PUSH": "1", "STYR_NO_BANNER": "1"]
        app.launch()
        let row = app.buttons["work-row"].firstMatch
        XCTAssertTrue(row.waitForExistence(timeout: 10), "the session list shows a Work row")
        XCTAssertTrue(row.label.contains("1 needs you · 2 active · 1 ready"), row.label)
        row.tap()

        let rows = app.buttons.matching(identifier: "work-list-row")
        XCTAssertTrue(rows.firstMatch.waitForExistence(timeout: 5), "the Work list opened")
        XCTAssertEqual(rows.count, 4)
        XCTAssertTrue(rows.element(boundBy: 0).label.contains("Weekly dependency bump"), "needs you first")
        let feature = rows.element(boundBy: 1)
        XCTAssertTrue(feature.label.contains("Cap upload retries at five"), feature.label)
        XCTAssertTrue(feature.label.contains("step 1 of 6"), "progress hint on the row: \(feature.label)")
        feature.tap()

        XCTAssertTrue(app.staticTexts["work-latest"].waitForExistence(timeout: 3), "the item's progress opened")
        XCTAssertTrue(app.staticTexts["Cap upload retries at five"].exists)
        XCTAssertTrue(app.buttons["work-helper"].exists)
    }
}
