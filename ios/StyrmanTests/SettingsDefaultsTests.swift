import UIKit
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

final class AppThemeTests: XCTestCase {
    func testStandardIsDefault() {
        XCTAssertEqual(AppTheme.key, "appTheme")
        XCTAssertEqual(AppTheme.defaultValue, .standard)
        XCTAssertEqual(AppTheme.defaultValue.rawValue, "standard")
    }

    func testStandardPaletteMatchesLightAndDark() {
        let colors: [(Theme.Palette, UInt32, UInt32)] = [
            (.canvas, 0xFAF9F5, 0x141413),
            (.surface, 0xFFFFFF, 0x242423),
            (.bubble, 0xF0EEE6, 0x31302E),
            (.hairline, 0xE5E3DA, 0x3C3B38),
            (.border, 0xE5E3DA, 0x3C3B38),
            (.textPrimary, 0x141413, 0xF5F4EE),
            (.ownMessage, 0x141413, 0xF5F4EE),
            (.textSecondary, 0x73726C, 0xA3A19A),
            (.accent, 0x141413, 0xF5F4EE),
            (.attention, 0xA86400, 0xFFCF83),
            (.error, 0xC93B3B, 0xF06A6A),
            (.reasoning, 0x4B6472, 0x92ABAC),
            (.codeFill, 0xEDEBE3, 0x2D2C2A),
            (.codeBlockFill, 0xE8E5DA, 0x0E0E0D),
            (.codeBlockBorder, 0xCBC7B8, 0x4A4945),
            (.solid, 0x15181C, 0xF2F2F4),
            (.onSolid, 0xFFFFFF, 0x15181C),
            (.live, 0x2EA043, 0x3FB950),
            (.diffAdded, 0x1A7F37, 0x56D364),
            (.diffRemoved, 0xCF222E, 0xF47067),
            (.claude, 0xB4532A, 0xF0936B),
            (.codex, 0x0F7B5A, 0x4CC79A),
            (.antigravity, 0x1F5FD1, 0x7AA7FF),
            (.unknownAgent, 0x5E6168, 0xA6A9B0)
        ]
        for (swatch, light, dark) in colors {
            let color = UIColor(swatch.color(in: .standard))
            XCTAssertEqual(hex(color, in: .light), light)
            XCTAssertEqual(hex(color, in: .dark), dark)
        }
    }

    func testCodePaletteIgnoresSystemAppearance() {
        let colors: [(Theme.Palette, UInt32)] = [
            (.canvas, 0x0D1110), (.surface, 0x151B18), (.bubble, 0x151B18),
            (.hairline, 0x243028), (.border, 0x3A4A3F),
            (.textPrimary, 0xC9D4C6), (.ownMessage, 0xE6EDF3), (.textSecondary, 0x8A978D),
            (.accent, 0x7EE787), (.live, 0x7EE787), (.attention, 0xE3B341), (.error, 0xFF7B72),
            (.reasoning, 0x8A978D), (.diffAdded, 0x7EE787), (.diffRemoved, 0xFF7B72),
            (.claude, 0xFF9E6B), (.codex, 0x4CC79A), (.antigravity, 0x7AA7FF)
        ]
        for (swatch, expected) in colors {
            let color = UIColor(swatch.color(in: .code))
            XCTAssertEqual(hex(color, in: .light), expected)
            XCTAssertEqual(hex(color, in: .dark), expected)
        }
    }

    @MainActor
    func testSelectableReplyKeepsPlainTextColorWithAgentTint() throws {
        let text = ReplyText.inlineProse("Reply `code` [link](https://example.com)")
        let tint = Theme.Palette.claude.color(in: .code)
        let base = Theme.Palette.textPrimary.color(in: .code)
        let code = SelectableText.render(text, theme: .code, codeAgentTint: tint)
        let codeText = code.string as NSString

        func color(in reply: NSAttributedString, at index: Int) throws -> UIColor {
            try XCTUnwrap(reply.attribute(.foregroundColor, at: index, effectiveRange: nil) as? UIColor)
        }

        XCTAssertEqual(try color(in: code, at: 0), UIColor(base))
        for word in ["code", "link"] {
            XCTAssertEqual(try color(in: code, at: codeText.range(of: word).location), UIColor(base))
        }

        let standard = SelectableText.render(text, theme: .standard, codeAgentTint: tint)
        XCTAssertEqual(try color(in: standard, at: 0), UIColor(Theme.Palette.textPrimary.color(in: .standard)))
        XCTAssertEqual(standard, SelectableText.render(text, theme: .standard))
        let own = SelectableText.render(text, theme: .code, ownPrompt: true, codeAgentTint: tint)
        XCTAssertEqual(own, SelectableText.render(text, theme: .code, ownPrompt: true))
    }

    func testThemeRadiiAndConversationLabels() {
        let standard = AppTheme.standard
        let code = AppTheme.code
        let standardRadii = Theme.Radius(theme: standard)
        let codeRadii = Theme.Radius(theme: code)
        XCTAssertEqual([standardRadii.control, standardRadii.card, standardRadii.composer], [10, 18, 20])
        XCTAssertEqual([codeRadii.control, codeRadii.card, codeRadii.composer], [6, 6, 6])

        let statuses: [SessionStatus] = [.working, .needsApproval, .waiting, .error, .done, .unknown]
        XCTAssertEqual(statuses.map(standard.label(for:)), ["Working", "Needs approval", "Answered", "Error", "Done", "—"])
        XCTAssertEqual(statuses.map(code.label(for:)), ["[working…]", "[needs you]", "[answered]", "[error]", "[done]", "[—]"])
        XCTAssertEqual(standard.promptPrefix, "")
        XCTAssertEqual(code.promptPrefix, "$ ")
        XCTAssertEqual(standard.reasoningLabel(noteCount: 1), "Reasoning")
        XCTAssertEqual(standard.reasoningLabel(noteCount: 2), "Reasoning · 2 notes")
        XCTAssertEqual(code.reasoningLabel(noteCount: 2), "// reasoning · 2 notes")
        XCTAssertEqual(standard.approvalLabel("Allow once", allow: true), "Allow once")
        XCTAssertEqual(standard.approvalLabel("Deny", allow: false), "Deny")
        XCTAssertEqual(code.approvalLabel("Allow once", allow: true), "[ Allow ]")
        XCTAssertEqual(code.approvalLabel("Deny", allow: false), "[ Deny ]")
    }

    func testCodeWorkingBarPhasesAndTheme() {
        XCTAssertEqual((0...5).map(CodeWorkingBar.text(phase:)),
                       ["▓░░░░", "▓▓░░░", "▓▓▓░░", "▓▓▓▓░", "▓▓▓▓▓", "▓░░░░"])
        XCTAssertTrue(AppTheme.code.showsWorkingBar(for: .working))
        XCTAssertFalse(AppTheme.standard.showsWorkingBar(for: .working))
        for status in [SessionStatus.needsApproval, .waiting, .error, .done, .unknown] {
            XCTAssertFalse(AppTheme.code.showsWorkingBar(for: status))
        }
    }

    func testReplyFontFollowsTheViewsTextSize() {
        let large = ReplyFont.sans.uiFont(in: .code, typeSize: .large).pointSize
        let medium = ReplyFont.sans.uiFont(in: .code, typeSize: .medium).pointSize
        XCTAssertLessThan(medium, large)
    }

    func testCodeThemeTextOneSizeSmallerOnPhoneOnly() {
        XCTAssertEqual(AppTheme.typeSize(.large, code: true, phone: true), .medium)
        XCTAssertEqual(AppTheme.typeSize(.xSmall, code: true, phone: true), .xSmall)
        XCTAssertEqual(AppTheme.typeSize(.large, code: false, phone: true), .large)
        XCTAssertEqual(AppTheme.typeSize(.large, code: true, phone: false), .large)
        XCTAssertEqual(AppTheme.typeSize(.large, code: false, phone: true, step: 2), .xxLarge)
        XCTAssertEqual(AppTheme.typeSize(.large, code: true, phone: true, step: -2), .xSmall)
        XCTAssertEqual(AppTheme.typeSize(.xxxLarge, code: false, phone: false, step: 2), .xxxLarge)
        XCTAssertEqual(AppTheme.typeSize(.large, code: false, phone: false, step: 0), .large)
        XCTAssertEqual(AppTextSize.defaultValue, .standard)
    }

    private func hex(_ color: UIColor, in style: UIUserInterfaceStyle) -> UInt32 {
        let resolved = color.resolvedColor(with: UITraitCollection(userInterfaceStyle: style))
        var red: CGFloat = 0
        var green: CGFloat = 0
        var blue: CGFloat = 0
        var alpha: CGFloat = 0
        XCTAssertTrue(resolved.getRed(&red, green: &green, blue: &blue, alpha: &alpha))
        XCTAssertEqual(alpha, 1)
        return (UInt32((red * 255).rounded()) << 16)
            | (UInt32((green * 255).rounded()) << 8)
            | UInt32((blue * 255).rounded())
    }
}
