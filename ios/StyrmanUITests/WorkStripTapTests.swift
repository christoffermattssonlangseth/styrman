import XCTest

/// Tap test for the Work strip on the demo app (not in project.yml: run it with the
/// lead's uitest harness, `UITEST=WorkStripTapTests`, after copying this file next
/// to SwitchTests.swift). Opens the demo lead, expands its strip, opens a row and
/// jumps to that item's helper session.
final class WorkStripTapTests: XCTestCase {
    func testOpenStripRowAndHelper() throws {
        let app = XCUIApplication()
        app.launchEnvironment = ["STYR_DEMO": "1", "STYR_NO_PUSH": "1", "STYR_NO_BANNER": "1"]
        app.launch()
        let lead = app.descendants(matching: .any)
            .matching(NSPredicate(format: "label CONTAINS 'Upload retries'")).firstMatch
        XCTAssertTrue(lead.waitForExistence(timeout: 10), "demo lead in the list")
        lead.tap()

        let strip = app.buttons["work-strip"].firstMatch
        XCTAssertTrue(strip.waitForExistence(timeout: 5), "the lead shows its Work strip")
        XCTAssertTrue(strip.label.contains("1 in progress · 1 ready to install"), strip.label)
        XCTAssertFalse(app.buttons["work-item"].firstMatch.exists, "collapsed by default")

        strip.tap()
        let row = app.buttons["work-item"].firstMatch
        XCTAssertTrue(row.waitForExistence(timeout: 3), "expanded: one row per item")
        XCTAssertEqual(app.buttons.matching(identifier: "work-item").count, 2)

        row.tap()
        let helper = app.buttons["work-helper"].firstMatch
        XCTAssertTrue(helper.waitForExistence(timeout: 3), "the sheet lists the helper")
        XCTAssertTrue(app.staticTexts["Cap upload retries at five"].exists)
        XCTAssertTrue(app.staticTexts["work-latest"].exists, "progress first: the latest status")
        helper.tap()

        let helperTitle = app.descendants(matching: .any)
            .matching(NSPredicate(format: "label CONTAINS 'Jitter tests'")).firstMatch
        XCTAssertTrue(helperTitle.waitForExistence(timeout: 5), "opened the helper")
        XCTAssertFalse(app.buttons["work-helper"].exists, "the sheet closed")
    }
}
