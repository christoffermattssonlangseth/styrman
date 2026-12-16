import SwiftUI
#if os(macOS)
import AppKit
#elseif canImport(UIKit)
import UIKit
#endif

/// Modern bridge logbook theme: warm paper neutrals, ink interactive chrome,
/// amber for attention, red for errors/destructive, green for live.
enum Theme {
    /// The conversation's and the message box's width: a comfortable line on the
    /// phone and iPad, wider in the Mac's window (720, then 940, left large margins
    /// in a big window).
    #if targetEnvironment(macCatalyst) || os(macOS)
    static let readingWidth: CGFloat = 1280
    #else
    static let readingWidth: CGFloat = 720
    #endif

    /// Interactive chrome colour: ink (no competing hue on toolbars or controls).
    static let accent = textPrimary
    static let attention = dyn(0xA86400, 0xFFCF83)
    static let error = dyn(0xC93B3B, 0xF06A6A)
    static let ink = Color(red: 0.067, green: 0.071, blue: 0.078)
    /// A solid main button: near-black in light mode, near-white in dark.
    static let solid = dyn(0x15181C, 0xF2F2F4)
    static let onSolid = dyn(0xFFFFFF, 0x15181C)
    static let mono = Font.system(.callout, design: .monospaced)

    enum Radius {
        static let control: CGFloat = 10
        static let card: CGFloat = 18
        static let composer: CGFloat = 20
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
    /// The page everything sits on.
    static let canvas = dyn(0xFAF9F5, 0x141413)
    /// Cards, list blocks, the composer (visibly lifted off canvas in dark mode).
    static let surface = dyn(0xFFFFFF, 0x242423)
    /// The user's messages and quiet fills.
    static let bubble = dyn(0xF0EEE6, 0x31302E)
    static let hairline = dyn(0xE5E3DA, 0x3C3B38)
    static let textPrimary = dyn(0x141413, 0xF5F4EE)
    static let textSecondary = dyn(0x73726C, 0xA3A19A)
    /// An agent's reasoning: the average of the Claude, agy and Codex colours
    /// (see `color(for:)`), a slate blue-grey that sits with all three.
    static let reasoning = dyn(0x4B6472, 0x92ABAC)
    static let codeFill = dyn(0xEDEBE3, 0x2D2C2A)
    /// Code blocks in replies: set clearly apart from the page and from cards.
    static let codeBlockFill = dyn(0xE8E5DA, 0x0E0E0D)
    static let codeBlockBorder = dyn(0xCBC7B8, 0x4A4945)
    static let live = dyn(0x2EA043, 0x3FB950)
    /// Diff lines: green added, red removed, legible as text in both modes.
    static let diffAdded = dyn(0x1A7F37, 0x56D364)
    static let diffRemoved = dyn(0xCF222E, 0xF47067)

    static func color(for status: SessionStatus) -> Color {
        switch status {
        // Amber only when it's blocked on you (an approval or a question); a
        // finished turn waiting for your next prompt is quiet.
        case .needsApproval: attention
        case .error: error
        case .working, .waiting, .done, .unknown: .secondary
        }
    }

    static func label(for status: SessionStatus) -> String {
        switch status {
        case .working: "Working"
        case .needsApproval: "Needs approval"
        case .waiting: "Answered"
        case .error: "Error"
        case .done: "Done"
        case .unknown: "—"
        }
    }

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
        switch self {
        case .serif: .system(.body, design: .serif)
        case .sans: .body
        }
    }

    #if canImport(UIKit)
    var uiFont: UIFont {
        let sans = UIFont.preferredFont(forTextStyle: .body)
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

    func body(content: Content) -> some View {
        let shape = RoundedRectangle(cornerRadius: radius, style: .continuous)
        content
            .background(filled ? Theme.surface : Color.clear, in: shape)
            .overlay(shape.strokeBorder(Theme.hairline, lineWidth: 1))
            .overlay(alignment: .leading) {
                if let accentBar {
                    Rectangle().fill(accentBar).frame(width: 3)
                }
            }
            .clipShape(shape)
    }
}

extension View {
    func styrmanCard(
        accentBar: Color? = nil,
        radius: CGFloat = Theme.Radius.card,
        filled: Bool = true
    ) -> some View {
        modifier(StyrmanCardModifier(accentBar: accentBar, radius: radius, filled: filled))
    }
}

/// Primary action button: solid ink fill, contrasting text, 10pt radius, >= 44pt tap target on iOS;
/// compact Mac-sized button on Mac Catalyst.
struct StyrmanPrimaryButtonStyle: ButtonStyle {
    var fullWidth: Bool = false

    func makeBody(configuration: Configuration) -> some View {
        #if targetEnvironment(macCatalyst)
        let shape = RoundedRectangle(cornerRadius: 7, style: .continuous)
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
        let shape = RoundedRectangle(cornerRadius: 7, style: .continuous)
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
        let shape = RoundedRectangle(cornerRadius: 7, style: .continuous)
        configuration.label
            .font(.callout.weight(.medium))
            .foregroundStyle(filled ? Color.white : Theme.error)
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
            .foregroundStyle(filled ? Color.white : Theme.error)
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
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @ScaledMetric(relativeTo: .caption2) private var dotSize: CGFloat = 7

    var body: some View {
        let tint = Theme.color(for: status)
        let highlighted = status == .needsApproval || status == .waiting || status == .error
        HStack(spacing: 5) {
            Circle()
                .fill(status == .working ? Theme.textPrimary : tint)
                .frame(width: dotSize, height: dotSize)
                .opacity(status == .working && !reduceMotion ? 0.85 : 1)
            Text(Theme.label(for: status)).font(.caption.weight(.medium))
        }
        .padding(.horizontal, Theme.Spacing.sm).padding(.vertical, Theme.Spacing.xs)
        .background(highlighted ? tint.opacity(0.12) : Color.clear, in: Capsule())
        .foregroundStyle(highlighted ? .primary : .secondary)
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
        case .claude: return dyn(0xB4532A, 0xF0936B)       // warm orange
        case .antigravity: return dyn(0x1F5FD1, 0x7AA7FF)  // blue
        case .codex: return dyn(0x0F7B5A, 0x4CC79A)        // green
        case .pty, .unknown: return dyn(0x5E6168, 0xA6A9B0) // grey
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
        let r = radius * factor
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
            .background(c.opacity(0.14), in: RoundedRectangle(cornerRadius: 6, style: .continuous))
            .overlay(RoundedRectangle(cornerRadius: 6, style: .continuous).strokeBorder(c.opacity(0.32)))
            .foregroundStyle(c)
            .accessibilityLabel("Agent: \(agent.displayName)")
    }
}
