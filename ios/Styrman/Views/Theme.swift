import Observation
import SwiftUI
#if os(macOS)
import AppKit
#elseif canImport(UIKit)
import UIKit
#endif

enum AppTheme: String, CaseIterable, Identifiable {
    case standard
    case code

    static let key = "appTheme"
    static let defaultValue: AppTheme = .standard

    var id: String { rawValue }
    var label: String { self == .code ? "Code" : "Standard" }
    var isCode: Bool { self == .code }

    func radius(_ standard: CGFloat) -> CGFloat { isCode ? 6 : standard }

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

    func showsWorkingBar(for status: SessionStatus) -> Bool { isCode && status == .working }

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

    func update(_ save: () -> Void) {
        registrar.withMutation(of: self, keyPath: \.value, save)
    }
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

extension View {
    func appThemeAppearance() -> some View {
        modifier(AppThemeAppearance())
    }
}

private struct AppThemeAppearance: ViewModifier {
    @Environment(\.dynamicTypeSize) private var typeSize
    @AppStorage(AppTextSize.key) private var textSize = AppTextSize.defaultValue

    func body(content: Content) -> some View {
        let theme = Theme.selected
        content
            .dynamicTypeSize(AppTheme.typeSize(typeSize, code: theme.isCode, phone: AppTheme.isPhone,
                                               step: textSize.rawValue))
            .fontDesign(theme.isCode ? .monospaced : nil)
            .preferredColorScheme(theme.isCode ? .dark : nil)
            .background {
                if theme.isCode { Theme.canvas.ignoresSafeArea() }
            }
    }
}

/// Modern bridge logbook theme: warm paper neutrals, ink interactive chrome,
/// amber for attention, red for errors/destructive, green for live.
enum Theme {
    fileprivate static let preference = AppThemePreference()
    static var selected: AppTheme { preference.value }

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
        static var control: CGFloat { Radius(theme: selected).control }
        static var card: CGFloat { Radius(theme: selected).card }
        static var composer: CGFloat { Radius(theme: selected).composer }

        let theme: AppTheme
        var control: CGFloat { theme.radius(10) }
        var card: CGFloat { theme.radius(18) }
        var composer: CGFloat { theme.radius(20) }
    }

    enum Spacing {
        static let xs: CGFloat = 4
        static let sm: CGFloat = 8
        static let md: CGFloat = 12
        static let lg: CGFloat = 16
    }

    enum Motion {
        static let snappy = Animation.snappy(duration: 0.2)
    }

    // Warm neutrals, like a terminal on paper.
    private static func dyn(_ light: UInt32, _ dark: UInt32) -> Color {
        #if os(macOS)
        Color(nsColor: NSColor(name: nil) { appearance in
            let isDark = appearance.bestMatch(from: [.darkAqua, .aqua]) == .darkAqua
            return NSColor(hex: isDark ? dark : light)
        })
        #else
        Color(UIColor { UIColor(hex: $0.userInterfaceStyle == .dark ? dark : light) })
        #endif
    }
    struct Palette {
        static let canvas = Palette(0xFAF9F5, 0x141413, 0x0D1110)
        static let surface = Palette(0xFFFFFF, 0x242423, 0x151B18)
        static let bubble = Palette(0xF0EEE6, 0x31302E, 0x151B18)
        static let hairline = Palette(0xE5E3DA, 0x3C3B38, 0x243028)
        static let textPrimary = Palette(0x141413, 0xF5F4EE, 0xC9D4C6)
        static let textSecondary = Palette(0x73726C, 0xA3A19A, 0x8A978D)
        static let reasoning = Palette(0x4B6472, 0x92ABAC, 0x8A978D)
        static let codeFill = Palette(0xEDEBE3, 0x2D2C2A, 0x151B18)
        static let codeBlockFill = Palette(0xE8E5DA, 0x0E0E0D, 0x151B18)
        static let codeBlockBorder = Palette(0xCBC7B8, 0x4A4945, 0x3A4A3F)
        static let live = Palette(0x2EA043, 0x3FB950, 0x7EE787)
        static let diffAdded = Palette(0x1A7F37, 0x56D364, 0x7EE787)
        static let diffRemoved = Palette(0xCF222E, 0xF47067, 0xFF7B72)
        static let attention = Palette(0xA86400, 0xFFCF83, 0xE3B341)
        static let error = Palette(0xC93B3B, 0xF06A6A, 0xFF7B72)
        static let solid = Palette(0x15181C, 0xF2F2F4, 0x7EE787)
        static let onSolid = Palette(0xFFFFFF, 0x15181C, 0x0D1110)
        static let ownMessage = Palette(0x141413, 0xF5F4EE, 0xE6EDF3)
        static let accent = Palette(0x141413, 0xF5F4EE, 0x7EE787)
        static let border = Palette(0xE5E3DA, 0x3C3B38, 0x3A4A3F)
        static let claude = Palette(0xB4532A, 0xF0936B, 0xFF9E6B)
        static let antigravity = Palette(0x1F5FD1, 0x7AA7FF, 0x7AA7FF)
        static let codex = Palette(0x0F7B5A, 0x4CC79A, 0x4CC79A)
        static let unknownAgent = Palette(0x5E6168, 0xA6A9B0, 0x8A978D)
        let standard: Color
        let code: Color

        private init(_ light: UInt32, _ dark: UInt32, _ code: UInt32) {
            standard = dyn(light, dark)
            self.code = Color(
                .sRGB,
                red: Double((code >> 16) & 0xFF) / 255,
                green: Double((code >> 8) & 0xFF) / 255,
                blue: Double(code & 0xFF) / 255
            )
        }

        func color(in theme: AppTheme) -> Color { theme.isCode ? code : standard }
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

    func body(content: Content) -> some View {
        let theme = Theme.selected
        let outlined = theme.isCode && codeTitle != nil
        let shape = RoundedRectangle(cornerRadius: theme.radius(radius), style: .continuous)
        content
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
            if Theme.selected.isCode {
                RoundedRectangle(cornerRadius: 6, style: .continuous)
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
                if code { RoundedRectangle(cornerRadius: 6).fill(Theme.Palette.surface.code) }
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

struct CodeWorkingBar: View {
    let status: SessionStatus
    /// The agent's colour (Claude orange, Codex green, agy blue); green without one.
    var color: Color? = nil

    var body: some View {
        if Theme.selected.showsWorkingBar(for: status) { Indicator(color: color ?? Theme.Palette.live.code) }
    }

    nonisolated static func text(phase: Int) -> String {
        let filled = Int(phase.magnitude % 5) + 1
        return String(repeating: "▓", count: filled) + String(repeating: "░", count: 5 - filled)
    }

    private struct Indicator: View {
        let color: Color
        @Environment(\.accessibilityReduceMotion) private var reduceMotion
        @Environment(\.scenePhase) private var scenePhase
        // On screen until a scroll view says otherwise: outside one (or before its
        // first report) the bar would otherwise never move.
        @State private var visible = true

        var body: some View {
            let paused = reduceMotion || !visible || scenePhase != .active
            TimelineView(.animation(minimumInterval: 0.5, paused: paused)) { context in
                Text(CodeWorkingBar.text(phase: paused ? 2 : Int(context.date.timeIntervalSinceReferenceDate * 2)))
                    .font(.system(.caption2, design: .monospaced))
                    .foregroundStyle(color)
                    .lineLimit(1)
                    .minimumScaleFactor(0.6)
                    .layoutPriority(1)
            }
            .onScrollVisibilityChange(threshold: 0.01) { visible = $0 }
            .onAppear { visible = true }
            .onDisappear { visible = false }
            .accessibilityHidden(true)
        }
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
            .frame(maxWidth: fullWidth ? .infinity : nil, minHeight: 44)
            .background(Theme.solid, in: RoundedRectangle(cornerRadius: Theme.Radius.control, style: .continuous))
            .opacity(configuration.isPressed ? 0.82 : 1)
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
            .frame(maxWidth: fullWidth ? .infinity : nil, minHeight: 44)
            .background(Theme.bubble, in: RoundedRectangle(cornerRadius: Theme.Radius.control, style: .continuous))
            .opacity(configuration.isPressed ? 0.78 : 1)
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
            .background(filled ? Theme.error : Color.clear, in: shape)
            .overlay(shape.strokeBorder(filled ? Color.clear : Theme.error.opacity(0.65), lineWidth: 1))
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
            .frame(maxWidth: fullWidth ? .infinity : nil, minHeight: 44)
            .background(filled ? Theme.error : Color.clear, in: shape)
            .overlay(shape.strokeBorder(filled ? Color.clear : Theme.error.opacity(0.65), lineWidth: 1))
            .opacity(configuration.isPressed ? 0.78 : 1)
            .contentShape(shape)
        #endif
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
    var showsWorkingBar = false
    var barColor: Color? = nil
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
            if showsWorkingBar { CodeWorkingBar(status: status, color: barColor) }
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
