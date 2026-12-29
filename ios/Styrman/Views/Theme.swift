import Observation
import SwiftUI
#if os(macOS)
import AppKit
#elseif canImport(UIKit)
import UIKit
#endif

struct EditOverlapBadge: View {
    var body: some View {
        Image(systemName: "square.on.square")
            .font(.caption2.weight(.semibold))
            .foregroundStyle(Theme.attention)
            .accessibilityLabel("Overlapping edits")
    }
}

enum AppTheme: String, CaseIterable, Identifiable {
    case standard
    case code

    static let key = "appTheme"
    static let defaultValue: AppTheme = .standard

    var id: String { rawValue }
    var label: String { self == .code ? "Code" : "Standard" }
    var isCode: Bool { self == .code }

    /// Code's corners are 6 in Classic. A look with tokens keeps the given radius.
    func radius(_ standard: CGFloat, tokens: LookTokens? = Theme.tokens) -> CGFloat {
        isCode && tokens == nil ? 6 : standard
    }

    func label(for status: SessionStatus) -> String {
        switch (self, status) {
        case (.code, .working): "[working…]"
        case (.code, .needsApproval): "[needs you]"
        case (.code, .waiting): "[answered]"
        case (.code, .error): "[error]"
        case (.code, .done): "[done]"
        case (.code, .unknown): "[—]"
        case (.standard, .working): "Working"
        case (.standard, .needsApproval): "Needs approval"
        case (.standard, .waiting): "Answered"
        case (.standard, .error): "Error"
        case (.standard, .done): "Done"
        case (.standard, .unknown): "—"
        }
    }

    var promptPrefix: String { isCode ? "$ " : "" }

    /// Monospaced text runs wide, so on the iPhone the Code theme sets text one
    /// size smaller than the system's text size. Standard, the iPad and the Mac keep it.
    /// `step` is the app's own Text size setting (-2…2) on top of that.
    static func typeSize(_ size: DynamicTypeSize, code: Bool, phone: Bool, step: Int = 0) -> DynamicTypeSize {
        let all = DynamicTypeSize.allCases
        guard let i = all.firstIndex(of: size) else { return size }
        let shift = step + (code && phone ? -1 : 0)
        guard shift != 0 else { return size }
        // Stays within the standard sizes unless the system already uses an accessibility size.
        let top = size.isAccessibilitySize ? all.count - 1 : (all.firstIndex(of: .xxxLarge) ?? all.count - 1)
        return all[min(max(i + shift, 0), max(top, i))]
    }

    static var isPhone: Bool {
        #if os(iOS) && !targetEnvironment(macCatalyst)
        UIDevice.current.userInterfaceIdiom == .phone
        #else
        false
        #endif
    }


    func reasoningLabel(noteCount: Int) -> String {
        if isCode { return "// reasoning · \(noteCount) notes" }
        return noteCount == 1 ? "Reasoning" : "Reasoning · \(noteCount) notes"
    }

    func approvalLabel(_ standard: String, allow: Bool) -> String {
        guard isCode else { return standard }
        return allow ? "[ Allow ]" : "[ Deny ]"
    }
}

/// Tracks reads of the single appearance preference by views using the shared palette.
private final class AppThemePreference: Observable, Sendable {
    private let registrar = ObservationRegistrar()

    var value: AppTheme {
        registrar.access(self, keyPath: \.value)
        return UserDefaults.standard.string(forKey: AppTheme.key).flatMap(AppTheme.init(rawValue:))
            ?? AppTheme.defaultValue
    }

    var look: AppLook {
        registrar.access(self, keyPath: \.look)
        return UserDefaults.standard.string(forKey: AppLook.key).flatMap(AppLook.init(rawValue:))
            ?? AppLook.defaultValue
    }

    func update(_ save: () -> Void) {
        registrar.withMutation(of: self, keyPath: \.value, save)
    }

    func updateLook(_ save: () -> Void) {
        registrar.withMutation(of: self, keyPath: \.look, save)
    }
}

/// How the theme is drawn. Classic is the app as it has always looked; the others
/// restyle colour, depth, corners and motion on top of the chosen theme (Standard or
/// Code) and change no wording, font or feature. A look without tokens draws as Classic.
enum AppLook: String, CaseIterable, Identifiable {
    case classic
    case nightBridge
    case harbour

    static let key = "appLook"
    static let defaultValue: AppLook = .classic

    var id: String { rawValue }

    var label: String {
        switch self {
        case .classic: "Classic"
        case .nightBridge: "Night Bridge"
        case .harbour: "Harbour"
        }
    }

    /// What the look specifies; nil draws as Classic.
    var tokens: LookTokens? {
        switch self {
        case .classic: nil
        case .nightBridge: Theme.NightBridge.tokens
        case .harbour: Theme.Harbour.tokens
        }
    }
}

/// Everything a look decides, in one value. The views ask `Theme` (colours, radii,
/// `Theme.tokens`), never a look by name, so a look is filled in or changed here only.
struct LookTokens: Equatable, Sendable {
    /// One colour in light and in dark.
    struct Tone: Equatable, Sendable {
        let light: UInt32
        let dark: UInt32
        let lightAlpha: Double
        let darkAlpha: Double
        /// Follows the system's appearance.
        let color: Color
        /// The dark one whatever the appearance: the Code theme is always dark.
        let darkColor: Color

        init(_ light: UInt32, _ dark: UInt32, lightAlpha: Double = 1, darkAlpha: Double = 1) {
            self.light = light
            self.dark = dark
            self.lightAlpha = lightAlpha
            self.darkAlpha = darkAlpha
            color = Theme.dyn(light, dark, lightAlpha: lightAlpha, darkAlpha: darkAlpha)
            darkColor = Theme.dyn(dark, dark, lightAlpha: darkAlpha, darkAlpha: darkAlpha)
        }

        func color(in theme: AppTheme) -> Color { theme.isCode ? darkColor : color }
    }

    /// The look's colours by what they are for. `Theme.Palette` maps the app's colour
    /// names onto these (`Theme.Palette.role`).
    enum Role: Sendable, CaseIterable {
        case canvas, surface1, surface2, surface3, well, hairline, cardBorder
        case text1, text2, text3
        case accent, onAccent, success, attention, error, reasoning
    }

    struct Colors: Equatable, Sendable {
        /// Behind everything.
        var canvas: Tone
        /// Cards and grouped rows.
        var surface1: Tone
        /// Controls on a card, your own prompt, inline code.
        var surface2: Tone
        /// Pressed, selected, hover.
        var surface3: Tone
        /// A command inside a card: sunk below it.
        var well: Tone
        /// Dividers between rows.
        var hairline: Tone
        /// A card's edge: layers are told apart by tone, so usually clear in the dark.
        var cardBorder: Tone
        var text1: Tone
        var text2: Tone
        /// Timestamps and counters only.
        var text3: Tone
        /// What you can press: send, Allow, selection.
        var accent: Tone
        var onAccent: Tone
        /// Done, connected, added lines.
        var success: Tone
        /// Needs you. Nothing else.
        var attention: Tone
        /// Deny, failed, removed lines.
        var error: Tone
        var reasoning: Tone

        func tone(_ role: Role) -> Tone {
            switch role {
            case .canvas: canvas
            case .surface1: surface1
            case .surface2: surface2
            case .surface3: surface3
            case .well: well
            case .hairline: hairline
            case .cardBorder: cardBorder
            case .text1: text1
            case .text2: text2
            case .text3: text3
            case .accent: accent
            case .onAccent: onAccent
            case .success: success
            case .attention: attention
            case .error: error
            case .reasoning: reasoning
            }
        }
    }

    /// Concentric: each is the one before plus its usual padding.
    struct Radii: Equatable, Sendable {
        /// Tags and small tinted squares.
        var chip: CGFloat
        /// Buttons, fields, wells, runs of tool calls.
        var control: CGFloat
        /// Cards, grouped blocks, prompt bubbles.
        var card: CGFloat
        /// The message box, a pinned approval.
        var float: CGFloat
    }

    struct Syntax: Equatable, Sendable {
        var keyword: Tone
        var string: Tone
        var number: Tone
    }

    var colors: Colors
    /// Source-only colours. Nil keeps the highlighter's existing colours.
    var syntax: Syntax? = nil
    var radii: Radii
    /// How much of its colour a card that needs you (or failed) takes, in dark and in light.
    /// It replaces Classic's 3 pt bar on the card's leading edge.
    var cardTintDark: Double
    var cardTintLight: Double
    /// Controls that float over content (message box, pinned approval, toasts) are Liquid
    /// Glass where the system has it. Rows and cards never are.
    var glass: Bool
    /// A button's and a list row's least height on the phone.
    var buttonMinHeight: CGFloat
    var rowMinHeight: CGFloat
    /// Tap targets of the message box's icon buttons, and the send button's disc.
    var composerTarget: CGFloat
    var sendDisc: CGFloat
    /// A session row grows into its conversation when opened (phone).
    var zoomIntoConversation: Bool
}

/// The app's own text size, a step or two from the system's (Settings > Display).
enum AppTextSize: Int, CaseIterable, Identifiable {
    case smallest = -2, smaller = -1, standard = 0, larger = 1, largest = 2
    static let key = "appTextSize"
    static let defaultValue = AppTextSize.standard
    var id: Int { rawValue }
    var label: String {
        switch self {
        case .smallest: "Smallest"
        case .smaller: "Smaller"
        case .standard: "Default"
        case .larger: "Larger"
        case .largest: "Largest"
        }
    }
}

struct AppTextSizePicker: View {
    @AppStorage(AppTextSize.key) private var size = AppTextSize.defaultValue

    var body: some View {
        Picker("Text size", selection: $size) {
            ForEach(AppTextSize.allCases) { Text($0.label).tag($0) }
        }
    }
}

struct AppLookPicker: View {
    @AppStorage(AppLook.key) private var selection = AppLook.defaultValue

    var body: some View {
        Picker("Look", selection: Binding(
            get: { selection },
            set: { value in Theme.preference.updateLook { selection = value } }
        )) {
            ForEach(AppLook.allCases) { Text($0.label).tag($0) }
        }
    }
}

struct AppThemePicker: View {
    @AppStorage(AppTheme.key) private var selection = AppTheme.defaultValue

    var body: some View {
        Picker("Theme", selection: Binding(
            get: { selection },
            set: { value in Theme.preference.update { selection = value } }
        )) {
            ForEach(AppTheme.allCases) { Text($0.label).tag($0) }
        }
    }
}

/// Modern bridge logbook theme: warm paper neutrals, ink interactive chrome,
/// amber for attention, red for errors/destructive, green for live.
enum Theme {
    fileprivate static let preference = AppThemePreference()
    static var selected: AppTheme { preference.value }
    /// The chosen look (Settings > Look), and what it specifies: nil draws as Classic.
    static var look: AppLook { preference.look }
    static var tokens: LookTokens? { look.tokens }

    /// Night Bridge: a ship's bridge at night, a chart table by day. Layers are told
    /// apart by tone instead of outlines, what floats is glass, and colour is kept for
    /// meaning: one green for what you can press, amber only for what needs you.
    /// (design/visual-refresh-lookfable.md)
    enum NightBridge {
        static let tokens: LookTokens? = LookTokens(
            colors: .init(
                canvas: .init(0xF6F4EE, 0x070A0C),
                surface1: .init(0xFFFFFF, 0x151C20),
                surface2: .init(0xEEEBE2, 0x202A2F),
                surface3: .init(0xE4E0D4, 0x2C383E),
                well: .init(0xEFECE3, 0x050708),
                hairline: .init(0xDDD9CC, 0x2C383E),
                cardBorder: .init(0xDDD9CC, 0x2C383E, darkAlpha: 0),
                text1: .init(0x10201C, 0xE8EEEC),
                text2: .init(0x54615D, 0x9AA8A5),
                text3: .init(0x7C8884, 0x7A8885),
                accent: .init(0x08724A, 0x6FE3A8),
                onAccent: .init(0xFFFFFF, 0x06130D),
                success: .init(0x15722F, 0x4CB782),
                attention: .init(0x8F5400, 0xF2B84B),
                error: .init(0xB92B2B, 0xFF6B6B),
                reasoning: .init(0x3F6272, 0x8FB0C2)
            ),
            radii: .init(chip: 8, control: 12, card: 20, float: 26),
            cardTintDark: 0.10,
            cardTintLight: 0.06,
            glass: true,
            buttonMinHeight: 48,
            rowMinHeight: 64,
            composerTarget: 44,
            sendDisc: 36,
            zoomIntoConversation: true
        )
    }

    /// Harbour: navy at night, cool paper by day. Blue for actions, amber for
    /// decisions and green for activity. (design/visual-refresh-lookastra.md)
    enum Harbour {
        static let tokens: LookTokens? = LookTokens(
            colors: .init(
                canvas: .init(0xF1F5F8, 0x0C141C),
                surface1: .init(0xFFFFFF, 0x16222E),
                surface2: .init(0xE1EAF1, 0x233546),
                surface3: .init(0xE1EAF1, 0x233546),
                well: .init(0xE5EDF3, 0x091119),
                hairline: .init(0xCAD6DF, 0x344758),
                cardBorder: .init(0xCAD6DF, 0x344758, lightAlpha: 0, darkAlpha: 0),
                text1: .init(0x14212F, 0xEAF1F7),
                text2: .init(0x465E71, 0xA2B5C5),
                text3: .init(0x465E71, 0xA2B5C5),
                accent: .init(0x005D93, 0x87CEFF),
                onAccent: .init(0xFFFFFF, 0x091119),
                success: .init(0x0E6A43, 0x68DB9E),
                attention: .init(0x864900, 0xFFC074),
                error: .init(0xA22C34, 0xFF9089),
                reasoning: .init(0x455A83, 0xA5B9DD)
            ),
            syntax: .init(
                keyword: .init(0x6941A0, 0xC6ADFF),
                string: .init(0x12645F, 0x91D7CF),
                number: .init(0x79396A, 0xE4B7DF)
            ),
            radii: .init(chip: 8, control: 8, card: 14, float: 16),
            // Token-based cards use a tint in place of the proposal's leading bar.
            cardTintDark: 0.10,
            cardTintLight: 0.06,
            glass: false,
            buttonMinHeight: 44,
            rowMinHeight: 44,
            composerTarget: 44,
            sendDisc: 32,
            zoomIntoConversation: false
        )
    }

    /// The conversation's and the message box's width: a comfortable line on the
    /// phone and iPad, wider in the Mac's window (720, then 940, left large margins
    /// in a big window).
    #if targetEnvironment(macCatalyst) || os(macOS)
    static let readingWidth: CGFloat = 1280
    #else
    static let readingWidth: CGFloat = 720
    #endif

    static let ink = Color(red: 0.067, green: 0.071, blue: 0.078)
    static let mono = Font.system(.callout, design: .monospaced)

    struct Radius {
        static var control: CGFloat { Radius(theme: selected, tokens: Theme.tokens).control }
        static var card: CGFloat { Radius(theme: selected, tokens: Theme.tokens).card }
        static var composer: CGFloat { Radius(theme: selected, tokens: Theme.tokens).composer }

        let theme: AppTheme
        var tokens: LookTokens? = nil
        var control: CGFloat { tokens?.radii.control ?? theme.radius(10, tokens: nil) }
        var card: CGFloat { tokens?.radii.card ?? theme.radius(18, tokens: nil) }
        var composer: CGFloat { tokens?.radii.float ?? theme.radius(20, tokens: nil) }
    }

    enum Spacing {
        static let xs: CGFloat = 4
        static let sm: CGFloat = 8
        static let md: CGFloat = 12
        static let lg: CGFloat = 16
        /// Between groups.
        static let xl: CGFloat = 24
        static let xxl: CGFloat = 32
    }

    enum Motion {
        /// A state changed.
        static let snappy = Animation.snappy(duration: 0.2)
        /// Layout moved: something opened or closed.
        static let settle = Animation.spring(response: 0.35, dampingFraction: 0.86)
        /// One thing only: an approval coming in.
        static let arrive = Animation.bouncy(duration: 0.4, extraBounce: 0.1)
    }

    // Warm neutrals, like a terminal on paper.
    fileprivate static func dyn(_ light: UInt32, _ dark: UInt32, lightAlpha: Double = 1, darkAlpha: Double = 1) -> Color {
        #if os(macOS)
        Color(nsColor: NSColor(name: nil) { appearance in
            let isDark = appearance.bestMatch(from: [.darkAqua, .aqua]) == .darkAqua
            return NSColor(hex: isDark ? dark : light).withAlphaComponent(isDark ? darkAlpha : lightAlpha)
        })
        #else
        Color(UIColor {
            let isDark = $0.userInterfaceStyle == .dark
            return UIColor(hex: isDark ? dark : light).withAlphaComponent(isDark ? darkAlpha : lightAlpha)
        })
        #endif
    }
    struct Palette {
        static let canvas = Palette(0xFAF9F5, 0x141413, 0x0D1110, .canvas)
        static let surface = Palette(0xFFFFFF, 0x242423, 0x151B18, .surface1)
        static let bubble = Palette(0xF0EEE6, 0x31302E, 0x151B18, .surface2)
        static let hairline = Palette(0xE5E3DA, 0x3C3B38, 0x243028, .hairline)
        static let textPrimary = Palette(0x141413, 0xF5F4EE, 0xC9D4C6, .text1)
        static let textSecondary = Palette(0x73726C, 0xA3A19A, 0x8A978D, .text2)
        static let reasoning = Palette(0x4B6472, 0x92ABAC, 0x8A978D, .reasoning)
        static let codeFill = Palette(0xEDEBE3, 0x2D2C2A, 0x151B18, .surface2)
        static let codeBlockFill = Palette(0xE8E5DA, 0x0E0E0D, 0x151B18, .surface1)
        static let codeBlockBorder = Palette(0xCBC7B8, 0x4A4945, 0x3A4A3F, .cardBorder)
        static let live = Palette(0x2EA043, 0x3FB950, 0x7EE787, .success)
        static let diffAdded = Palette(0x1A7F37, 0x56D364, 0x7EE787, .success)
        static let diffRemoved = Palette(0xCF222E, 0xF47067, 0xFF7B72, .error)
        static let attention = Palette(0xA86400, 0xFFCF83, 0xE3B341, .attention)
        static let error = Palette(0xC93B3B, 0xF06A6A, 0xFF7B72, .error)
        static let solid = Palette(0x15181C, 0xF2F2F4, 0x7EE787, .accent)
        static let onSolid = Palette(0xFFFFFF, 0x15181C, 0x0D1110, .onAccent)
        static let ownMessage = Palette(0x141413, 0xF5F4EE, 0xE6EDF3, .text1)
        static let accent = Palette(0x141413, 0xF5F4EE, 0x7EE787, .accent)
        static let border = Palette(0xE5E3DA, 0x3C3B38, 0x3A4A3F, .hairline)
        static let claude = Palette(0xB4532A, 0xF0936B, 0xFF9E6B)
        static let antigravity = Palette(0x1F5FD1, 0x7AA7FF, 0x7AA7FF)
        static let codex = Palette(0x0F7B5A, 0x4CC79A, 0x4CC79A)
        static let unknownAgent = Palette(0x5E6168, 0xA6A9B0, 0x8A978D)
        /// Classic's colours.
        let classicStandard: Color
        let classicCode: Color
        /// What this colour is in a look with tokens; nil keeps Classic's (the agents' colours).
        let role: LookTokens.Role?

        /// In the look that is chosen.
        var standard: Color { color(in: .standard, tokens: Theme.tokens) }
        var code: Color { color(in: .code, tokens: Theme.tokens) }

        private init(_ light: UInt32, _ dark: UInt32, _ code: UInt32, _ role: LookTokens.Role? = nil) {
            classicStandard = dyn(light, dark)
            classicCode = Color(
                .sRGB,
                red: Double((code >> 16) & 0xFF) / 255,
                green: Double((code >> 8) & 0xFF) / 255,
                blue: Double(code & 0xFF) / 255
            )
            self.role = role
        }

        func color(in theme: AppTheme) -> Color { color(in: theme, tokens: Theme.tokens) }

        /// Pure: the colour in a theme, as a look's tokens draw it (nil: Classic).
        func color(in theme: AppTheme, tokens: LookTokens?) -> Color {
            if let tokens, let role { return tokens.colors.tone(role).color(in: theme) }
            return theme.isCode ? classicCode : classicStandard
        }
    }

    static var canvas: Color { Palette.canvas.color(in: selected) }
    static var surface: Color { Palette.surface.color(in: selected) }
    static var bubble: Color { Palette.bubble.color(in: selected) }
    static var hairline: Color { Palette.hairline.color(in: selected) }
    static let codeConversationTint = 0.0
    static let codeProseTint = 0.0

    /// Blend an agent's colour into a Code theme colour.
    static func agentHint(_ base: Color, _ tint: Color?, by amount: Double) -> Color {
        guard let tint, amount > 0 else { return base }
        return base.mix(with: tint, by: amount)
    }
    /// Code's line-drawn card outlines, softened so the screen reads less boxy.
    static let codeOutlineOpacity: Double = 0.25
    static var textPrimary: Color { Palette.textPrimary.color(in: selected) }
    static var textSecondary: Color { Palette.textSecondary.color(in: selected) }
    static var reasoning: Color { Palette.reasoning.color(in: selected) }
    static var codeFill: Color { Palette.codeFill.color(in: selected) }
    static var codeBlockFill: Color { Palette.codeBlockFill.color(in: selected) }
    static var codeBlockBorder: Color { Palette.codeBlockBorder.color(in: selected) }
    static var live: Color { Palette.live.color(in: selected) }
    static var diffAdded: Color { Palette.diffAdded.color(in: selected) }
    static var diffRemoved: Color { Palette.diffRemoved.color(in: selected) }
    static var attention: Color { Palette.attention.color(in: selected) }
    static var error: Color { Palette.error.color(in: selected) }
    static var solid: Color { Palette.solid.color(in: selected) }
    static var onSolid: Color { Palette.onSolid.color(in: selected) }
    static var ownMessage: Color { Palette.ownMessage.color(in: selected) }
    static var accent: Color { Palette.accent.color(in: selected) }
    static var border: Color { Palette.border.color(in: selected) }
    /// A command inside a card. Classic: the code fill.
    static var well: Color { tokens?.colors.well.color(in: selected) ?? codeFill }
    /// Pressed, selected, hover. Classic: nil (each view keeps its own).
    static var pressed: Color? { tokens?.colors.surface3.color(in: selected) }
    /// Timestamps and counters. Classic: nil (each view keeps its own).
    static var quiet: Color? { tokens?.colors.text3.color(in: selected) }
    /// A finished step and a failed one. Classic: the system's green and red.
    static var stepDone: Color { tokens == nil ? .green : diffAdded }
    static var stepFailed: Color { tokens == nil ? .red : error }
    /// A warning in the conversation. Classic: the system's orange.
    static var warning: Color { tokens == nil ? .orange : attention }
    /// A card that needs you (or failed). Classic: the plain surface (a bar on its
    /// leading edge says it). A look with tokens: the surface with some of `tint` in it.
    static func cardFill(tint: Color?) -> Color {
        guard let tokens, let tint else { return surface }
        return surface.mix(with: tint, by: selected.isCode ? tokens.cardTintDark : tokens.cardTintLight)
    }
    /// A card's edge. Classic: the hairline.
    static var cardBorder: Color { tokens?.colors.cardBorder.color(in: selected) ?? hairline }

    static func color(for status: SessionStatus) -> Color {
        switch status {
        case .needsApproval: attention
        case .error: error
        case .working: selected.isCode ? live : .secondary
        case .waiting, .done, .unknown: selected.isCode ? textSecondary : .secondary
        }
    }

    static func label(for status: SessionStatus) -> String { selected.label(for: status) }

    static func symbol(for kind: ToolKind) -> String {
        switch kind {
        case .execute: "terminal"
        case .read: "doc.text"
        case .edit: "pencil"
        case .delete: "trash"
        case .move: "arrow.right.doc.on.clipboard"
        case .search: "magnifyingglass"
        case .fetch: "globe"
        case .think: "list.bullet.clipboard"
        case .mcp: "puzzlepiece.extension"
        case .other: "wrench.and.screwdriver"
        }
    }
}

/// User-selectable prose font for assistant replies (UI stays SF Pro, code stays SF Mono).
enum ReplyFont: String, CaseIterable, Identifiable {
    case serif
    case sans

    static let key = "replyFont"
    static let defaultValue: ReplyFont = .serif

    var id: String { rawValue }

    var label: String {
        switch self {
        case .serif: "Serif"
        case .sans: "Sans"
        }
    }

    var font: Font {
        if Theme.selected.isCode { return .system(.body, design: .monospaced) }
        return switch self {
        case .serif: .system(.body, design: .serif)
        case .sans: .body
        }
    }

    #if canImport(UIKit)
    /// `typeSize`: the text size the SwiftUI view is drawn at (Code on the iPhone
    /// is a step below the system's); without it, the system's own size.
    func uiFont(in theme: AppTheme, typeSize: DynamicTypeSize? = nil) -> UIFont {
        let traits = typeSize.map { UITraitCollection(preferredContentSizeCategory: UIContentSizeCategory($0)) }
        let sans = UIFont.preferredFont(forTextStyle: .body, compatibleWith: traits)
        if theme.isCode { return UIFont.monospacedSystemFont(ofSize: sans.pointSize, weight: .regular) }
        switch self {
        case .serif:
            return sans.fontDescriptor.withDesign(.serif).map { UIFont(descriptor: $0, size: 0) } ?? sans
        case .sans:
            return sans
        }
    }
    #endif
}

// MARK: - Shared Card & Button Primitives

/// One card style across the app: surface fill, 1pt hairline border, no drop shadow,
/// and an optional 3pt leading bar (amber or red) when action is required.
struct StyrmanCardModifier: ViewModifier {
    var accentBar: Color? = nil
    var radius: CGFloat = Theme.Radius.card
    var filled: Bool = true
    var codeTitle: String? = nil
    @Environment(\.colorScheme) private var scheme

    @ViewBuilder
    func body(content: Content) -> some View {
        if let tokens = Theme.tokens {
            lookBody(content: content, tokens: tokens)
        } else {
            classicBody(content: content)
        }
    }

    /// Tone instead of lines: no bar on the leading edge; a card that needs you takes
    /// some of that colour all over. Code's titled cards keep the line their title sits on.
    private func lookBody(content: Content, tokens: LookTokens) -> some View {
        let theme = Theme.selected
        let outlined = theme.isCode && codeTitle != nil
        let shape = RoundedRectangle(cornerRadius: radius, style: .continuous)
        let amount = scheme == .dark || theme.isCode ? tokens.cardTintDark : tokens.cardTintLight
        let fill: Color = if let accentBar {
            filled ? Theme.surface.mix(with: accentBar, by: amount) : accentBar.opacity(amount)
        } else {
            filled ? Theme.surface : .clear
        }
        return content
            .background(fill, in: shape)
            .overlay(shape.strokeBorder(outlined ? Theme.hairline : Theme.cardBorder, lineWidth: 1))
            .clipShape(shape)
            .overlay(alignment: .topLeading) {
                if theme.isCode, let codeTitle { CodeBorderTitle(title: codeTitle) }
            }
    }

    private func classicBody(content: Content) -> some View {
        let theme = Theme.selected
        let outlined = theme.isCode && codeTitle != nil
        let shape = RoundedRectangle(cornerRadius: theme.radius(radius), style: .continuous)
        return content
            .background(filled ? Theme.surface : Color.clear, in: shape)
            .overlay(shape.strokeBorder(outlined ? Theme.Palette.border.code.opacity(Theme.codeOutlineOpacity) : Theme.hairline, lineWidth: 1))
            .overlay(alignment: .leading) {
                if let accentBar {
                    Rectangle().fill(accentBar).frame(width: 3)
                }
            }
            .clipShape(shape)
            .overlay(alignment: .topLeading) {
                if theme.isCode, let codeTitle { CodeBorderTitle(title: codeTitle) }
            }
    }
}

extension View {
    func styrmanCard(
        accentBar: Color? = nil,
        radius: CGFloat = Theme.Radius.card,
        filled: Bool = true,
        codeTitle: String? = nil
    ) -> some View {
        modifier(StyrmanCardModifier(accentBar: accentBar, radius: radius, filled: filled,
                                     codeTitle: codeTitle))
    }

    func codeOutline(title: String? = nil) -> some View {
        overlay {
            // A look with tokens keeps the line only where a title sits on it.
            if Theme.selected.isCode, Theme.tokens == nil || title != nil {
                RoundedRectangle(cornerRadius: Theme.tokens?.radii.control ?? 6, style: .continuous)
                    .strokeBorder(Theme.Palette.border.code.opacity(Theme.codeOutlineOpacity), lineWidth: 1)
                    .allowsHitTesting(false)
            }
        }
        .overlay(alignment: .topLeading) {
            if Theme.selected.isCode, let title { CodeBorderTitle(title: title) }
        }
    }

    func codeCard(title: String? = nil) -> some View {
        let code = Theme.selected.isCode
        return padding(code ? 10 : 0)
            .background {
                if code { RoundedRectangle(cornerRadius: Theme.tokens?.radii.control ?? 6).fill(Theme.Palette.surface.code) }
            }
            .codeOutline(title: title)
    }
}

struct CodeBorderTitle: View {
    let title: String

    var body: some View {
        Text(title)
            .font(.system(.caption, design: .monospaced).weight(.medium))
            .foregroundStyle(Theme.Palette.textSecondary.code)
            .lineLimit(1)
            .padding(.horizontal, 4)
            .background(Theme.Palette.surface.code)
            .padding(.horizontal, 10)
            .alignmentGuide(.top) { $0.height / 2 }
            .allowsHitTesting(false)
            .accessibilityAddTraits(.isHeader)
    }
}

struct CodeBlockCursor: View {
    var color: Color? = nil
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @Environment(\.scenePhase) private var scenePhase

    var body: some View {
        TimelineView(.animation(minimumInterval: 0.5, paused: reduceMotion || scenePhase != .active)) { context in
            Text("█")
                .foregroundStyle(color ?? Theme.Palette.accent.code)
                .opacity(reduceMotion || scenePhase != .active || Int(context.date.timeIntervalSinceReferenceDate * 2) % 2 == 0 ? 1 : 0)
        }
        .allowsHitTesting(false)
        .accessibilityHidden(true)
    }
}

/// Primary action button: solid ink fill, contrasting text, 10pt radius, >= 44pt tap target on iOS;
/// compact Mac-sized button on Mac Catalyst.
struct StyrmanPrimaryButtonStyle: ButtonStyle {
    var fullWidth: Bool = false

    func makeBody(configuration: Configuration) -> some View {
        #if targetEnvironment(macCatalyst)
        let shape = RoundedRectangle(cornerRadius: Theme.selected.radius(7), style: .continuous)
        configuration.label
            .font(.callout.weight(.medium))
            .foregroundStyle(Theme.onSolid)
            .padding(.horizontal, 12)
            .padding(.vertical, 6)
            .frame(maxWidth: fullWidth ? .infinity : nil, minHeight: 30)
            .background(Theme.solid, in: shape)
            .opacity(configuration.isPressed ? 0.82 : 1)
            .contentShape(shape)
            .hoverEffect(.highlight)
        #else
        configuration.label
            .font(.subheadline.weight(.semibold))
            .foregroundStyle(Theme.onSolid)
            .padding(.horizontal, Theme.Spacing.md)
            .padding(.vertical, 10)
            .frame(maxWidth: fullWidth ? .infinity : nil, minHeight: Theme.tokens?.buttonMinHeight ?? 44)
            .background(Theme.solid, in: RoundedRectangle(cornerRadius: Theme.Radius.control, style: .continuous))
            .opacity(configuration.isPressed ? 0.82 : 1)
            .lookPress(configuration.isPressed)
            .contentShape(RoundedRectangle(cornerRadius: Theme.Radius.control, style: .continuous))
        #endif
    }
}

/// Secondary action button: bubble fill, ink text, 10pt radius, >= 44pt tap target on iOS;
/// compact Mac-sized button on Mac Catalyst.
struct StyrmanSecondaryButtonStyle: ButtonStyle {
    var fullWidth: Bool = false

    func makeBody(configuration: Configuration) -> some View {
        #if targetEnvironment(macCatalyst)
        let shape = RoundedRectangle(cornerRadius: Theme.selected.radius(7), style: .continuous)
        configuration.label
            .font(.callout.weight(.medium))
            .foregroundStyle(Theme.textPrimary)
            .padding(.horizontal, 12)
            .padding(.vertical, 6)
            .frame(maxWidth: fullWidth ? .infinity : nil, minHeight: 30)
            .background(Theme.bubble, in: shape)
            .overlay(shape.strokeBorder(Theme.hairline, lineWidth: 0.75))
            .opacity(configuration.isPressed ? 0.78 : 1)
            .contentShape(shape)
            .hoverEffect(.highlight)
        #else
        configuration.label
            .font(.subheadline.weight(.semibold))
            .foregroundStyle(Theme.textPrimary)
            .padding(.horizontal, Theme.Spacing.md)
            .padding(.vertical, 10)
            .frame(maxWidth: fullWidth ? .infinity : nil, minHeight: Theme.tokens?.buttonMinHeight ?? 44)
            .background(Theme.bubble, in: RoundedRectangle(cornerRadius: Theme.Radius.control, style: .continuous))
            .opacity(configuration.isPressed ? 0.78 : 1)
            .lookPress(configuration.isPressed)
            .contentShape(RoundedRectangle(cornerRadius: Theme.Radius.control, style: .continuous))
        #endif
    }
}

/// Destructive action button: outlined red by default; filled red only for final irreversible confirms.
struct StyrmanDestructiveButtonStyle: ButtonStyle {
    var fullWidth: Bool = false
    var filled: Bool = false

    func makeBody(configuration: Configuration) -> some View {
        #if targetEnvironment(macCatalyst)
        let shape = RoundedRectangle(cornerRadius: Theme.selected.radius(7), style: .continuous)
        configuration.label
            .font(.callout.weight(.medium))
            .foregroundStyle(filled ? (Theme.selected.isCode ? Theme.onSolid : Color.white) : Theme.error)
            .padding(.horizontal, 12)
            .padding(.vertical, 6)
            .frame(maxWidth: fullWidth ? .infinity : nil, minHeight: 30)
            .background(filled ? Theme.error : Theme.denyWash, in: shape)
            .overlay(shape.strokeBorder(filled ? Color.clear : Theme.denyStroke, lineWidth: 1))
            .opacity(configuration.isPressed ? 0.78 : 1)
            .contentShape(shape)
            .hoverEffect(.highlight)
        #else
        let shape = RoundedRectangle(cornerRadius: Theme.Radius.control, style: .continuous)
        configuration.label
            .font(.subheadline.weight(.semibold))
            .foregroundStyle(filled ? (Theme.selected.isCode ? Theme.onSolid : Color.white) : Theme.error)
            .padding(.horizontal, Theme.Spacing.md)
            .padding(.vertical, 10)
            .frame(maxWidth: fullWidth ? .infinity : nil, minHeight: Theme.tokens?.buttonMinHeight ?? 44)
            .background(filled ? Theme.error : Theme.denyWash, in: shape)
            .overlay(shape.strokeBorder(filled ? Color.clear : Theme.denyStroke, lineWidth: 1))
            .opacity(configuration.isPressed ? 0.78 : 1)
            .lookPress(configuration.isPressed)
            .contentShape(shape)
        #endif
    }
}

struct LookPromptButtonStyle: ButtonStyle {
    enum Kind { case allow, deny, other }
    let kind: Kind

    func makeBody(configuration: Configuration) -> some View {
        Face(kind: kind, label: configuration.label, pressed: configuration.isPressed)
    }

    /// A view of its own: a button style doesn't reliably see `isEnabled`.
    private struct Face: View {
        let kind: Kind
        let label: ButtonStyleConfiguration.Label
        let pressed: Bool
        @Environment(\.isEnabled) private var enabled

        var body: some View {
            let shape = RoundedRectangle(cornerRadius: Theme.tokens?.radii.chip ?? 6, style: .continuous)
            label
                .foregroundStyle(kind == .allow ? Theme.onSolid : kind == .deny ? Theme.error : Theme.textPrimary)
                .padding(.horizontal, 10).padding(.vertical, 6)
                .background(kind == .allow ? Theme.solid : kind == .deny ? Theme.error.opacity(0.14) : Theme.bubble,
                            in: shape)
                .contentShape(shape)
                .opacity(enabled ? (pressed ? 0.8 : 1) : 0.5)
                .lookPress(pressed)
        }
    }
}

extension Theme {
    /// An unfilled Deny or destructive button. Classic: clear with a red line.
    /// A look with tokens: a red wash, no line.
    static var denyWash: Color { tokens == nil ? .clear : error.opacity(0.14) }
    static var denyStroke: Color { tokens == nil ? error.opacity(0.65) : .clear }
}

extension View {
    /// A look with tokens: a button gives a little when pressed. Classic: nothing.
    @ViewBuilder
    func lookPress(_ pressed: Bool) -> some View {
        if Theme.tokens != nil {
            scaleEffect(pressed ? 0.97 : 1).animation(Theme.Motion.snappy, value: pressed)
        } else {
            self
        }
    }

    /// The terminal-style prompt's `[y] approve`, `[n] deny`, `[o] open`: plain words in
    /// Classic; in a look with tokens the same words on a button's shape.
    @ViewBuilder
    func lookPromptButton(_ kind: LookPromptButtonStyle.Kind) -> some View {
        if Theme.tokens != nil {
            buttonStyle(LookPromptButtonStyle(kind: kind))
        } else {
            self
        }
    }

    /// A control that floats over content (a toast, a jump button, the message box, a
    /// pinned approval). Classic: the material it had. A look with glass: Liquid Glass,
    /// with a cast of `tint` where given. Once per screen: never on a row of a list
    /// or of the conversation.
    @ViewBuilder
    func floatingSurface<S: Shape>(_ classic: Material, in shape: S, tint: Color? = nil) -> some View {
        if Theme.tokens?.glass == true {
            if #available(iOS 26.0, macOS 26.0, *) {
                glassEffect(tint.map { Glass.regular.tint($0.opacity(0.12)) } ?? Glass.regular, in: shape)
            } else {
                background(classic, in: shape)
                    .overlay(shape.stroke(Theme.hairline, lineWidth: 1))
            }
        } else {
            background(classic, in: shape)
        }
    }
}

struct WheelMark: View {
    var size: CGFloat = 28
    var body: some View {
        Image("Wheel").resizable().scaledToFit().frame(width: size, height: size).accessibilityHidden(true)
    }
}

struct StatusChip: View {
    let status: SessionStatus
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @ScaledMetric(relativeTo: .caption2) private var dotSize: CGFloat = 7

    var body: some View {
        let tint = Theme.color(for: status)
        let highlighted = status == .needsApproval || status == .waiting || status == .error
        HStack(spacing: 5) {
            Circle()
                .fill(status == .working && !Theme.selected.isCode ? Theme.textPrimary : tint)
                .frame(width: dotSize, height: dotSize)
                .opacity(status == .working && !reduceMotion ? 0.85 : 1)
            Text(Theme.label(for: status)).font(.caption.weight(.medium))
                .lineLimit(1)
        }
        .padding(.horizontal, Theme.Spacing.sm).padding(.vertical, Theme.Spacing.xs)
        .background(highlighted ? tint.opacity(0.12) : Color.clear, in: Capsule())
        .foregroundStyle(Theme.selected.isCode
                         ? AnyShapeStyle(tint)
                         : AnyShapeStyle(highlighted ? HierarchicalShapeStyle.primary : .secondary))
        .contentTransition(.opacity)
        .animation(reduceMotion ? nil : Theme.Motion.snappy, value: status)
        .accessibilityElement(children: .combine)
    }
}

extension Theme {
    /// One color per agent, used for its badge and controls. Light/dark variants are
    /// tuned so the badge text stays readable (4.5:1) on its own tint.
    static func color(for agent: AgentKind) -> Color {
        switch agent {
        case .claude: return Palette.claude.color(in: selected)
        case .antigravity: return Palette.antigravity.color(in: selected)
        case .codex: return Palette.codex.color(in: selected)
        case .pty, .unknown: return Palette.unknownAgent.color(in: selected)
        }
    }
}

#if os(macOS)
extension NSColor {
    convenience init(hex: UInt32) {
        self.init(srgbRed: CGFloat((hex >> 16) & 0xFF) / 255, green: CGFloat((hex >> 8) & 0xFF) / 255,
                  blue: CGFloat(hex & 0xFF) / 255, alpha: 1)
    }
}
#elseif canImport(UIKit)
extension UIColor {
    convenience init(hex: UInt32) {
        self.init(red: CGFloat((hex >> 16) & 0xFF) / 255, green: CGFloat((hex >> 8) & 0xFF) / 255,
                  blue: CGFloat(hex & 0xFF) / 255, alpha: 1)
    }
}
#endif

extension Theme {
    /// A glyph per agent, for its avatar.
    static func symbol(for agent: AgentKind) -> String {
        switch agent {
        case .claude: "asterisk"
        case .codex: "chevron.left.forwardslash.chevron.right"
        case .antigravity: "atom"
        case .pty, .unknown: "terminal"
        }
    }
}

/// A rounded-square agent avatar for bold session and Inbox cards.
struct AgentSquareAvatar: View {
    let agent: AgentKind
    var size: CGFloat = 40
    var radius: CGFloat = 11
    @Environment(\.colorScheme) private var scheme
    @ScaledMetric(relativeTo: .body) private var scale: CGFloat = 1

    var body: some View {
        let c = Theme.color(for: agent)
        let factor = min(max(scale, 1), 1.3)
        let box = size * factor
        let r = Theme.selected.radius(radius * factor)
        Image(systemName: Theme.symbol(for: agent))
            .font(size <= 30 ? .caption.weight(.semibold) : .body.weight(.semibold))
            .foregroundStyle(c)
            .frame(width: box, height: box)
            .background(
                c.opacity(scheme == .dark ? 0.22 : 0.15),
                in: RoundedRectangle(cornerRadius: r, style: .continuous)
            )
            .accessibilityLabel(agent.displayName)
    }
}

/// A tinted avatar identifies the agent in lists and headers.
struct AgentAvatar: View {
    let agent: AgentKind
    var size: CGFloat = 34
    @ScaledMetric(relativeTo: .body) private var scale: CGFloat = 1

    var body: some View {
        let c = Theme.color(for: agent)
        let box = size * min(scale, 1.35)
        Image(systemName: Theme.symbol(for: agent))
            .font(size <= 24 ? .caption.weight(.medium) : .subheadline.weight(.medium))
            .foregroundStyle(c)
            .frame(width: box, height: box)
            .background(c.opacity(0.12), in: Circle())
            .accessibilityLabel(agent.displayName)
    }
}

struct AgentBadge: View {
    let agent: AgentKind
    var body: some View {
        let c = Theme.color(for: agent)
        Text(agent.displayName)
            .font(.caption2.weight(.semibold))
            .padding(.horizontal, 7).padding(.vertical, 3)
            .background(c.opacity(0.14), in: RoundedRectangle(cornerRadius: Theme.selected.radius(6), style: .continuous))
            .overlay(RoundedRectangle(cornerRadius: Theme.selected.radius(6), style: .continuous).strokeBorder(c.opacity(0.32)))
            .foregroundStyle(c)
            .accessibilityLabel("Agent: \(agent.displayName)")
    }
}
