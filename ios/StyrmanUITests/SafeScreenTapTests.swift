import XCTest

/// Tap test for the safe screen (not in project.yml: run it with the lead's uitest
/// harness, `UITEST=SafeScreenTapTests`, like `WorkStripTapTests`). Sample data, no Mac.
final class SafeScreenTapTests: XCTestCase {
    func testTwoFailedLaunchesOpenItAndItApprovesAndSends() throws {
        let app = XCUIApplication()
        app.launchEnvironment = ["STYR_LAUNCH_FAILURES": "2", "STYR_SAFE_SAMPLE": "1", "STYR_NO_PUSH": "1"]
        app.launch()

        let allow = app.buttons["safe-allow"].firstMatch
        XCTAssertTrue(allow.waitForExistence(timeout: 10), "the open request")
        XCTAssertTrue(app.staticTexts["cargo test"].exists)
        allow.tap()
        XCTAssertTrue(allow.waitForNonExistence(timeout: 5), "answered, so gone")

        app.buttons["safe-session"].firstMatch.tap()
        XCTAssertTrue(app.staticTexts["The **plain** last reply."].waitForExistence(timeout: 5), "no Markdown")
        let box = app.descendants(matching: .any)["safe-message"].firstMatch
        box.tap()
        box.typeText("carry on")
        app.buttons["safe-send"].firstMatch.tap()
        XCTAssertTrue(app.staticTexts["Sent ✓"].waitForExistence(timeout: 5))

        app.navigationBars.buttons.firstMatch.tap()
        app.buttons["safe-try-full"].firstMatch.tap()
        XCTAssertTrue(app.buttons["safe-try-full"].waitForNonExistence(timeout: 5), "the full app")
    }

    /// Real process exits: two launches die in the theme's setup, and the third
    /// shows the safe screen without running it.
    func testRealProcessExitsOpenItWithoutTheThemeSetup() throws {
        let app = XCUIApplication()
        let dying = ["STYR_CRASH_IN_THEME": "1", "STYR_SAFE_SAMPLE": "1", "STYR_NO_PUSH": "1"]
        for n in 0..<2 {
            app.launchEnvironment = n == 0 ? dying.merging(["STYR_LAUNCH_FAILURES": "0"]) { $1 } : dying
            app.launch()
            XCTAssertTrue(app.wait(for: .notRunning, timeout: 10), "launch \(n + 1) dies")
        }
        app.launchEnvironment = dying
        app.launch()
        XCTAssertTrue(app.buttons["safe-try-full"].waitForExistence(timeout: 10), "the safe screen")
        XCTAssertFalse(app.wait(for: .notRunning, timeout: 4), "and it stays up")
    }
}
