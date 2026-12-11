import XCTest
@testable import Styrman

/// Pins what people get before they touch a setting. A default changed by a
/// refactor (the conversation font did once) changes the app for everyone who
/// never opened Settings, and nothing else notices. If one of these fails,
/// the change needs the owner's OK; then update the test in the same commit.
/// Stored settings without a named default are pinned by `ios/settings-defaults.txt`
/// (checked by `scripts/check defaults`).
final class SettingsDefaultsTests: XCTestCase {
    private let legacyKey = "terminalLook"
    private var savedLegacy: Any?

    override func setUp() {
        savedLegacy = UserDefaults.standard.object(forKey: legacyKey)
    }

    override func tearDown() {
        UserDefaults.standard.set(savedLegacy, forKey: legacyKey)
    }

    func testConversationStyleDefaultsToTerminal() {
        UserDefaults.standard.removeObject(forKey: legacyKey)
        XCTAssertEqual(ConversationStyle.defaultValue, .terminal)
    }

    func testConversationStyleFollowsTheOldTerminalLookSwitch() {
        UserDefaults.standard.set(false, forKey: legacyKey)
        XCTAssertEqual(ConversationStyle.defaultValue, .chat)
        UserDefaults.standard.set(true, forKey: legacyKey)
        XCTAssertEqual(ConversationStyle.defaultValue, .terminal)
    }

    func testTerminalTextSize() {
        XCTAssertEqual(TerminalLook.sizeKey, "terminalTextSize")
        #if targetEnvironment(macCatalyst)
        XCTAssertEqual(TerminalLook.Size.standard, .large)
        #else
        XCTAssertEqual(TerminalLook.Size.standard, .small)
        #endif
    }

    func testReplyFontAndTextFirst() {
        XCTAssertEqual(ReplyFont.key, "replyFont")
        XCTAssertEqual(ReplyFont.defaultValue, .serif)
        XCTAssertEqual(TextFirst.defaultOn, true)
    }

    func testStorageKeysDoNotMove() {
        // Renaming a key silently resets everyone's choice to the default.
        XCTAssertEqual(ConversationStyle.key, "conversationStyle")
        XCTAssertEqual(ConversationStyle.workbenchKey, "workbenchTerminalDefault")
        XCTAssertEqual(WorkbenchLayout.key, "sessionLayout")
    }
}
