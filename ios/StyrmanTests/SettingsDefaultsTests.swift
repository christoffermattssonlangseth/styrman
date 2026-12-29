import SwiftUI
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

/// The Look setting (Classic / Night Bridge / Harbour) and how a look's tokens reach
/// the app's colours and corners. Classic must stay what it was: with no tokens every
/// colour and radius is the one the theme always had.
final class AppLookTests: XCTestCase {
    private var saved: Any?

    override func setUp() {
        saved = UserDefaults.standard.object(forKey: AppLook.key)
        UserDefaults.standard.removeObject(forKey: AppLook.key)
        Theme.reloadSettings()
    }

    override func tearDown() {
        UserDefaults.standard.set(saved, forKey: AppLook.key)
        Theme.reloadSettings()
    }

    private func store(_ value: String) {
        UserDefaults.standard.set(value, forKey: AppLook.key)
        Theme.reloadSettings()
    }

    private func rgba(_ color: Color, _ style: UIUserInterfaceStyle) -> (hex: UInt32, alpha: Double) {
        let resolved = UIColor(color).resolvedColor(with: UITraitCollection(userInterfaceStyle: style))
        var r: CGFloat = 0, g: CGFloat = 0, b: CGFloat = 0, a: CGFloat = 0
        resolved.getRed(&r, green: &g, blue: &b, alpha: &a)
        let hex = UInt32((r * 255).rounded()) << 16 | UInt32((g * 255).rounded()) << 8 | UInt32((b * 255).rounded())
        return (hex, Double(a))
    }

    private static let swatches: [(name: String, swatch: Theme.Palette, role: LookTokens.Role?)] = [
        ("canvas", .canvas, .canvas), ("surface", .surface, .surface1), ("bubble", .bubble, .surface2),
        ("hairline", .hairline, .hairline), ("border", .border, .hairline),
        ("textPrimary", .textPrimary, .text1), ("ownMessage", .ownMessage, .text1),
        ("textSecondary", .textSecondary, .text2), ("reasoning", .reasoning, .reasoning),
        ("codeFill", .codeFill, .surface2), ("codeBlockFill", .codeBlockFill, .surface1),
        ("codeBlockBorder", .codeBlockBorder, .cardBorder),
        ("live", .live, .success), ("diffAdded", .diffAdded, .success), ("diffRemoved", .diffRemoved, .error),
        ("attention", .attention, .attention), ("error", .error, .error),
        ("solid", .solid, .accent), ("onSolid", .onSolid, .onAccent), ("accent", .accent, .accent),
        ("claude", .claude, nil), ("codex", .codex, nil), ("antigravity", .antigravity, nil),
        ("unknownAgent", .unknownAgent, nil)
    ]

    func testKeyDefaultAndCases() {
        XCTAssertEqual(AppLook.key, "appLook")
        XCTAssertEqual(AppLook.defaultValue, .classic)
        XCTAssertEqual(AppLook.allCases.map(\.rawValue), ["classic", "nightBridge", "harbour"])
        XCTAssertEqual(AppLook.allCases.map(\.label), ["Classic", "Night Bridge", "Harbour"])
    }

    func testUnsetOrUnknownIsClassic() {
        XCTAssertEqual(Theme.look, .classic)
        XCTAssertNil(Theme.tokens)
        store("somethingElse")
        XCTAssertEqual(Theme.look, .classic)
        XCTAssertNil(Theme.tokens)
    }

    func testStoredLookIsRead() {
        store(AppLook.nightBridge.rawValue)
        XCTAssertEqual(Theme.look, .nightBridge)
        XCTAssertEqual(Theme.tokens, Theme.NightBridge.tokens)
        XCTAssertEqual(Theme.Radius.card, 20)
        store(AppLook.harbour.rawValue)
        XCTAssertEqual(Theme.look, .harbour)
        XCTAssertEqual(Theme.tokens, Theme.Harbour.tokens)
        XCTAssertEqual(Theme.Radius.card, 14)
        XCTAssertEqual(rgba(Theme.Palette.solid.code, .light).hex, 0x87CEFF)
        XCTAssertEqual(rgba(Theme.Palette.live.standard, .light).hex, 0x0E6A43)
        XCTAssertEqual(rgba(Theme.Palette.attention.standard, .dark).hex, 0xFFC074)
    }

    func testOnlyClassicHasNoTokens() {
        XCTAssertNil(AppLook.classic.tokens)
        XCTAssertNotNil(AppLook.nightBridge.tokens)
        XCTAssertNotNil(AppLook.harbour.tokens)
    }

    func testWithoutTokensEveryColourIsClassics() {
        for (name, swatch, _) in Self.swatches {
            XCTAssertEqual(swatch.color(in: .standard, tokens: nil), swatch.classicStandard, name)
            XCTAssertEqual(swatch.color(in: .code, tokens: nil), swatch.classicCode, name)
            // The setting is unset here: the plain accessors are Classic's too.
            XCTAssertEqual(swatch.color(in: .standard), swatch.classicStandard, name)
            XCTAssertEqual(swatch.code, swatch.classicCode, name)
        }
    }

    func testPaletteRoles() {
        for (name, swatch, role) in Self.swatches {
            XCTAssertEqual(swatch.role, role, name)
        }
    }

    func testNightBridgeColoursFollowTheirRole() throws {
        let tokens = try XCTUnwrap(Theme.NightBridge.tokens)
        for (name, swatch, role) in Self.swatches {
            guard let role else {
                // The agents keep their colours in every look.
                XCTAssertEqual(swatch.color(in: .code, tokens: tokens), swatch.classicCode, name)
                XCTAssertEqual(swatch.color(in: .standard, tokens: tokens), swatch.classicStandard, name)
                continue
            }
            let tone = tokens.colors.tone(role)
            let standard = swatch.color(in: .standard, tokens: tokens)
            XCTAssertEqual(rgba(standard, .light).hex, tone.light, name)
            XCTAssertEqual(rgba(standard, .dark).hex, tone.dark, name)
            XCTAssertEqual(rgba(standard, .light).alpha, tone.lightAlpha, accuracy: 0.01, name)
            XCTAssertEqual(rgba(standard, .dark).alpha, tone.darkAlpha, accuracy: 0.01, name)
            // Code is always dark, whatever the system's appearance.
            let code = swatch.color(in: .code, tokens: tokens)
            XCTAssertEqual(rgba(code, .light).hex, tone.dark, name)
            XCTAssertEqual(rgba(code, .dark).hex, tone.dark, name)
        }
    }

    func testNightBridgeValues() throws {
        let tokens = try XCTUnwrap(Theme.NightBridge.tokens)
        let c = tokens.colors
        XCTAssertEqual([c.canvas.dark, c.surface1.dark, c.surface2.dark, c.surface3.dark],
                       [0x070A0C, 0x151C20, 0x202A2F, 0x2C383E])
        XCTAssertEqual([c.canvas.light, c.surface1.light, c.surface2.light, c.surface3.light],
                       [0xF6F4EE, 0xFFFFFF, 0xEEEBE2, 0xE4E0D4])
        XCTAssertEqual([c.accent.dark, c.success.dark, c.attention.dark, c.error.dark],
                       [0x6FE3A8, 0x4CB782, 0xF2B84B, 0xFF6B6B])
        XCTAssertEqual([c.accent.light, c.success.light, c.attention.light, c.error.light],
                       [0x08724A, 0x15722F, 0x8F5400, 0xB92B2B])
        // Layers are told apart by tone: a card has no edge in the dark, a hairline on paper.
        XCTAssertEqual(c.cardBorder.darkAlpha, 0)
        XCTAssertEqual(c.cardBorder.lightAlpha, 1)
        XCTAssertEqual(tokens.radii, .init(chip: 8, control: 12, card: 20, float: 26))
        XCTAssertEqual(tokens.buttonMinHeight, 48)
        XCTAssertEqual(tokens.rowMinHeight, 64)
        XCTAssertEqual(tokens.composerTarget, 44)
        XCTAssertTrue(tokens.glass)
    }

    func testHarbourColours() throws {
        let tokens = try XCTUnwrap(AppLook.harbour.tokens)
        func check(_ tone: LookTokens.Tone, _ light: UInt32, _ dark: UInt32, line: UInt = #line) {
            XCTAssertEqual(rgba(tone.color(in: .standard), .light).hex, light, line: line)
            XCTAssertEqual(rgba(tone.color(in: .standard), .dark).hex, dark, line: line)
            XCTAssertEqual(rgba(tone.color(in: .code), .light).hex, dark, line: line)
        }

        let c = tokens.colors
        check(c.canvas, 0xF1F5F8, 0x0C141C)
        check(c.surface1, 0xFFFFFF, 0x16222E)
        check(c.surface2, 0xE1EAF1, 0x233546)
        check(c.surface3, 0xE1EAF1, 0x233546)
        check(c.well, 0xE5EDF3, 0x091119)
        check(c.hairline, 0xCAD6DF, 0x344758)
        XCTAssertEqual(c.cardBorder.lightAlpha, 0)
        XCTAssertEqual(c.cardBorder.darkAlpha, 0)
        check(c.text1, 0x14212F, 0xEAF1F7)
        check(c.text2, 0x465E71, 0xA2B5C5)
        check(c.text3, 0x465E71, 0xA2B5C5)
        check(c.accent, 0x005D93, 0x87CEFF)
        check(c.onAccent, 0xFFFFFF, 0x091119)
        check(c.success, 0x0E6A43, 0x68DB9E)
        check(c.attention, 0x864900, 0xFFC074)
        check(c.error, 0xA22C34, 0xFF9089)
        check(c.reasoning, 0x455A83, 0xA5B9DD)

        XCTAssertNil(AppLook.nightBridge.tokens?.syntax)
        let syntax = try XCTUnwrap(tokens.syntax)
        check(syntax.keyword, 0x6941A0, 0xC6ADFF)
        check(syntax.string, 0x12645F, 0x91D7CF)
        check(syntax.number, 0x79396A, 0xE4B7DF)
    }

    func testHarbourGeometryAndPresentation() throws {
        let tokens = try XCTUnwrap(AppLook.harbour.tokens)
        XCTAssertEqual(tokens.radii.chip, 8)
        for theme in AppTheme.allCases {
            let radii = Theme.Radius(theme: theme, tokens: tokens)
            XCTAssertEqual([radii.control, radii.card, radii.composer], [8, 14, 16])
        }
        XCTAssertEqual(tokens.buttonMinHeight, 44)
        XCTAssertEqual(tokens.rowMinHeight, 44)
        XCTAssertEqual(tokens.composerTarget, 44)
        XCTAssertEqual(tokens.sendDisc, 32)
        XCTAssertFalse(tokens.glass)
        XCTAssertFalse(tokens.zoomIntoConversation)
    }

    func testRadiiWithAndWithoutTokens() throws {
        let tokens = try XCTUnwrap(Theme.NightBridge.tokens)
        for theme in AppTheme.allCases {
            let radii = Theme.Radius(theme: theme, tokens: tokens)
            XCTAssertEqual([radii.control, radii.card, radii.composer], [12, 20, 26])
            // A radius a view gives by number is kept: Code's 6 is Classic's.
            XCTAssertEqual(theme.radius(18, tokens: tokens), 18)
        }
        XCTAssertEqual(AppTheme.code.radius(18, tokens: nil), 6)
        XCTAssertEqual(AppTheme.standard.radius(18, tokens: nil), 18)
        let classic = Theme.Radius(theme: .code, tokens: nil)
        XCTAssertEqual([classic.control, classic.card, classic.composer], [6, 6, 6])
    }

    /// Changing a look's tokens updates the app's colours and corners.
    func testAnyTokensReachTheAppsColours() throws {
        var tokens = try XCTUnwrap(Theme.NightBridge.tokens)
        tokens.colors.canvas = .init(0x112233, 0x445566)
        tokens.colors.accent = .init(0xAA0000, 0x00AA00)
        tokens.radii.card = 9
        XCTAssertEqual(rgba(Theme.Palette.canvas.color(in: .standard, tokens: tokens), .light).hex, 0x112233)
        XCTAssertEqual(rgba(Theme.Palette.canvas.color(in: .code, tokens: tokens), .light).hex, 0x445566)
        XCTAssertEqual(rgba(Theme.Palette.solid.color(in: .standard, tokens: tokens), .dark).hex, 0x00AA00)
        XCTAssertEqual(Theme.Radius(theme: .code, tokens: tokens).card, 9)
    }
}

/// Settings > Try: every experiment has its own key, is off (or "as it was") by default,
/// and changes nothing while off.
final class LookExperimentsTests: XCTestCase {
    private static let boolKeys = [
        Experiments.underComposerKey, Experiments.typeRolesKey, Experiments.inboxApprovalLineKey,
        Experiments.liveCountdownKey, Experiments.reasoningSpringKey, Experiments.plainButtonLabelsKey,
        Experiments.boatAccentWaterKey, Experiments.themedStatusColorsKey, Experiments.scaledFixedSizesKey
    ]
    private static let allKeys = boolKeys + [InterfaceFont.key, CodeAppearance.key, AccentChoice.key, AppLook.key, AppTheme.key]
    private var saved: [String: Any] = [:]

    override func setUp() {
        for key in Self.allKeys {
            saved[key] = UserDefaults.standard.object(forKey: key)
            UserDefaults.standard.removeObject(forKey: key)
        }
        Theme.reloadSettings()
    }

    override func tearDown() {
        for key in Self.allKeys { UserDefaults.standard.set(saved[key], forKey: key) }
        Theme.reloadSettings()
    }

    private func set(_ value: Any, _ key: String) {
        UserDefaults.standard.set(value, forKey: key)
        Theme.reloadSettings()
    }

    private func hex(_ color: Color, _ style: UIUserInterfaceStyle) -> UInt32 {
        let resolved = UIColor(color).resolvedColor(with: UITraitCollection(userInterfaceStyle: style))
        var r: CGFloat = 0, g: CGFloat = 0, b: CGFloat = 0, a: CGFloat = 0
        resolved.getRed(&r, green: &g, blue: &b, alpha: &a)
        return UInt32((r * 255).rounded()) << 16 | UInt32((g * 255).rounded()) << 8 | UInt32((b * 255).rounded())
    }

    func testKeys() {
        XCTAssertEqual(InterfaceFont.key, "interfaceFont")
        XCTAssertEqual(CodeAppearance.key, "codeAppearance")
        XCTAssertEqual(AccentChoice.key, "try.accent")
        XCTAssertEqual(Self.boolKeys, [
            "try.underComposer", "try.typeRoles", "try.inboxApprovalLine", "try.liveCountdown",
            "try.reasoningSpring", "try.plainButtonLabels", "try.boatAccentWater",
            "try.themedStatusColors", "try.scaledFixedSizes"
        ])
    }

    func testDefaultsAreOff() {
        XCTAssertEqual(InterfaceFont.defaultValue, .mono)
        XCTAssertEqual(CodeAppearance.defaultValue, .dark)
        XCTAssertEqual(AccentChoice.defaultValue, .look)
        XCTAssertEqual(Theme.settings, LookSettings())
        XCTAssertEqual(LookSettings(), LookSettings(
            theme: .standard, look: .classic, interfaceFont: .mono, appearance: .dark, accent: .look,
            underComposer: false, typeRoles: false, inboxApprovalLine: false, liveCountdown: false,
            reasoningSpring: false, plainButtonLabels: false, boatAccentWater: false,
            themedStatusColors: false, scaledFixedSizes: false))
        XCTAssertFalse(Experiments.underComposer)
        XCTAssertFalse(Experiments.typeRoles)
        XCTAssertFalse(Experiments.inboxApprovalLine)
        XCTAssertFalse(Experiments.liveCountdown)
        XCTAssertFalse(Experiments.reasoningSpring)
        XCTAssertFalse(Experiments.plainButtonLabels)
        XCTAssertFalse(Experiments.boatAccentWater)
        XCTAssertFalse(Experiments.themedStatusColors)
        XCTAssertFalse(Experiments.scaledFixedSizes)
    }

    func testEachSwitchIsReadFromItsKey() {
        let reads: [(String, () -> Bool)] = [
            (Experiments.underComposerKey, { Experiments.underComposer }),
            (Experiments.typeRolesKey, { Experiments.typeRoles }),
            (Experiments.inboxApprovalLineKey, { Experiments.inboxApprovalLine }),
            (Experiments.liveCountdownKey, { Experiments.liveCountdown }),
            (Experiments.reasoningSpringKey, { Experiments.reasoningSpring }),
            (Experiments.plainButtonLabelsKey, { Experiments.plainButtonLabels }),
            (Experiments.boatAccentWaterKey, { Experiments.boatAccentWater }),
            (Experiments.themedStatusColorsKey, { Experiments.themedStatusColors }),
            (Experiments.scaledFixedSizesKey, { Experiments.scaledFixedSizes })
        ]
        for (key, read) in reads {
            set(true, key)
            XCTAssertTrue(read(), key)
            // Only that one: the others stay off.
            XCTAssertEqual(reads.filter { $0.1() }.count, 1, key)
            set(false, key)
            XCTAssertFalse(read(), key)
        }
    }

    func testInterfaceFont() {
        XCTAssertEqual(InterfaceFont.allCases.map(\.rawValue), ["mono", "labels", "system"])
        XCTAssertEqual(InterfaceFont.mono.rootDesign, .monospaced)
        // "System for names" keeps the interface monospaced: only the named labels change.
        XCTAssertEqual(InterfaceFont.labels.rootDesign, .monospaced)
        XCTAssertNil(InterfaceFont.system.rootDesign)
        set("system", InterfaceFont.key)
        XCTAssertEqual(Theme.settings.interfaceFont, .system)
        set("nonsense", InterfaceFont.key)
        XCTAssertEqual(Theme.settings.interfaceFont, .mono)
    }

    func testCodeAppearance() {
        XCTAssertEqual(CodeAppearance.allCases.map(\.rawValue), ["dark", "system"])
        // Dark (the default): Code's colours are fixed, whatever the system says.
        let fixed = Theme.Palette.canvas.color(in: .code, tokens: nil)
        XCTAssertEqual(fixed, Theme.Palette.canvas.classicCode)
        // System, Classic: Code in the dark, Standard's paper in the light.
        let auto = Theme.Palette.canvas.color(in: .code, tokens: nil, appearance: .system)
        XCTAssertEqual(hex(auto, .dark), 0x0D1110)
        XCTAssertEqual(hex(auto, .light), 0xFAF9F5)
        // System, Night Bridge: its own light and dark.
        let bridge = Theme.Palette.canvas.color(in: .code, tokens: Theme.NightBridge.tokens, appearance: .system)
        XCTAssertEqual(hex(bridge, .dark), 0x070A0C)
        XCTAssertEqual(hex(bridge, .light), 0xF6F4EE)
        // Standard is not touched by it.
        XCTAssertEqual(Theme.Palette.canvas.color(in: .standard, tokens: nil, appearance: .system),
                       Theme.Palette.canvas.classicStandard)
        set(AppTheme.code.rawValue, AppTheme.key)
        XCTAssertTrue(Theme.codeAlwaysDark)
        set("system", CodeAppearance.key)
        XCTAssertFalse(Theme.codeAlwaysDark)
    }

    func testAccent() {
        XCTAssertEqual(AccentChoice.allCases.map(\.rawValue), ["look", "green", "amber", "blue"])
        XCTAssertNil(AccentChoice.look.tones)
        for look in [nil, Theme.NightBridge.tokens] {
            for theme in AppTheme.allCases {
                // "Look's own" is the look's.
                XCTAssertEqual(Theme.Palette.solid.color(in: theme, tokens: look, accent: .look),
                               Theme.Palette.solid.color(in: theme, tokens: look))
                // A chosen accent colours what you press, in every look and theme.
                let blue = Theme.Palette.solid.color(in: theme, tokens: look, accent: .blue)
                XCTAssertEqual(hex(blue, .dark), 0x7AA7FF)
                XCTAssertEqual(hex(Theme.Palette.accent.color(in: theme, tokens: look, accent: .amber), .dark), 0xF2B84B)
                // Nothing else follows it.
                XCTAssertEqual(Theme.Palette.attention.color(in: theme, tokens: look, accent: .blue),
                               Theme.Palette.attention.color(in: theme, tokens: look))
                XCTAssertEqual(Theme.Palette.textPrimary.color(in: theme, tokens: look, accent: .blue),
                               Theme.Palette.textPrimary.color(in: theme, tokens: look))
            }
        }
        XCTAssertEqual(hex(Theme.Palette.solid.color(in: .standard, tokens: nil, accent: .green), .light), 0x08724A)
    }

    func testTypeRoles() {
        let mono = TypeScale(mono: true), system = TypeScale(mono: false)
        XCTAssertEqual(mono.font(.rowTitle), .system(.callout, weight: .semibold))
        XCTAssertEqual(system.font(.rowTitle), .system(.body, weight: .semibold))
        XCTAssertEqual(mono.font(.meta), .system(.caption))
        XCTAssertEqual(system.font(.meta), .system(.footnote))
        XCTAssertEqual(mono.font(.screenTitle), .system(.title2, weight: .bold))
        XCTAssertEqual(system.font(.screenTitle), .system(.largeTitle, weight: .bold))
        XCTAssertEqual(mono.font(.button), system.font(.button))
        XCTAssertEqual(mono.font(.micro), .system(.caption2, weight: .medium))
        // Off: the font the view had.
        XCTAssertEqual(Theme.font(.rowTitle, classic: .headline), .headline)
        set(true, Experiments.typeRolesKey)
        XCTAssertEqual(Theme.font(.rowTitle, classic: .headline), system.font(.rowTitle))
        set(AppTheme.code.rawValue, AppTheme.key)
        XCTAssertEqual(Theme.font(.rowTitle, classic: .headline), mono.font(.rowTitle))
        set("system", InterfaceFont.key)
        XCTAssertEqual(Theme.font(.rowTitle, classic: .headline), system.font(.rowTitle))
    }

    func testButtonLabelsWithoutBrackets() {
        XCTAssertEqual(AppTheme.code.approvalLabel("Allow once", allow: true, plain: false), "[ Allow ]")
        XCTAssertEqual(AppTheme.code.approvalLabel("Allow once", allow: true, plain: true), "Allow")
        XCTAssertEqual(AppTheme.code.approvalLabel("Deny", allow: false, plain: true), "Deny")
        XCTAssertEqual(AppTheme.standard.approvalLabel("Allow once", allow: true, plain: true), "Allow once")
        XCTAssertEqual(AppTheme.promptLabel("[y] approve", plain: false), "[y] approve")
        XCTAssertEqual(AppTheme.promptLabel("[y] approve", plain: true), "Approve")
        XCTAssertEqual(AppTheme.promptLabel("[n] deny", plain: true), "Deny")
        XCTAssertEqual(AppTheme.promptLabel("[o] open", plain: true), "Open")
        // Status words keep their brackets.
        XCTAssertEqual(AppTheme.code.label(for: .working), "[working…]")
        // Off by default.
        XCTAssertEqual(AppTheme.code.approvalLabel("Deny", allow: false), "[ Deny ]")
        XCTAssertEqual(AppTheme.promptLabel("[o] open"), "[o] open")
    }

    func testLiveCountdown() {
        let now = Date(timeIntervalSince1970: 1_000)
        XCTAssertEqual(ApprovalDeadline.remainingText(until: now.addingTimeInterval(272), now: now), "5 min left")
        XCTAssertEqual(ApprovalDeadline.remainingText(until: now.addingTimeInterval(272), now: now, live: true), "4:32")
        XCTAssertEqual(ApprovalDeadline.remainingText(until: now.addingTimeInterval(45), now: now), "45s left")
        XCTAssertEqual(ApprovalDeadline.remainingText(until: now.addingTimeInterval(45), now: now, live: true), "0:45")
        XCTAssertEqual(ApprovalDeadline.remainingText(until: now.addingTimeInterval(5), now: now, live: true), "0:05")
        XCTAssertNil(ApprovalDeadline.remainingText(until: now, now: now, live: true))
    }

    func testStatusColoursWaterBandAndFixedSizes() {
        XCTAssertEqual(Theme.stepDone, .green)
        XCTAssertEqual(Theme.stepFailed, .red)
        XCTAssertEqual(Theme.warning, .orange)
        XCTAssertEqual(Theme.water, Theme.textSecondary)
        XCTAssertEqual(Theme.band, Theme.canvas)
        XCTAssertEqual(Theme.fixed(10), 10)
        set(true, Experiments.themedStatusColorsKey)
        XCTAssertEqual(Theme.stepDone, Theme.diffAdded)
        XCTAssertEqual(Theme.stepFailed, Theme.error)
        XCTAssertEqual(Theme.warning, Theme.attention)
        set(true, Experiments.boatAccentWaterKey)
        XCTAssertEqual(Theme.water, Theme.accent)
        set(true, Experiments.underComposerKey)
        XCTAssertEqual(Theme.band, .clear)
        set(true, Experiments.scaledFixedSizesKey)
        XCTAssertEqual(Theme.fixed(10), UIFontMetrics.default.scaledValue(for: 10))
    }
}
