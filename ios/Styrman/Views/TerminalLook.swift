// The optional terminal conversation: monospaced prompts, plain replies, and
// shell-style tool lines and folded output.

import SwiftUI
#if os(macOS)
import AppKit
#endif

extension EnvironmentValues {
    /// The conversation is drawn as a terminal (Settings → Conversation style).
    @Entry var terminalLook = false
    /// Its text, at the size chosen in Settings.
    @Entry var terminalFont = TerminalLook.Size.standard.font
    @Entry var terminalTextSize = TerminalLook.Size.standard
}

extension View {
    func appThemeAppearance() -> some View {
        modifier(AppThemeAppearance())
    }
}

extension EnvironmentValues {
    /// The text sizes the app resolved at its root (app size stepped into Dynamic Type, plus
    /// the conversation size). A presenter reads this and hands it to what it presents
    /// (`carryingTextSize`), so a sheet does not depend on inheriting the environment.
    @Entry var textSizing: TextSizing? = nil
}

extension DynamicTypeSize {
    /// AppKit has no Dynamic Type: the size's ratio to the default (`.large`), from UIKit's body sizes.
    var macScale: CGFloat {
        switch self {
        case .xSmall: 14 / 17
        case .small: 15 / 17
        case .medium: 16 / 17
        case .large: 1
        case .xLarge: 19 / 17
        case .xxLarge: 21 / 17
        case .xxxLarge: 23 / 17
        case .accessibility1: 28 / 17
        case .accessibility2: 33 / 17
        case .accessibility3: 40 / 17
        case .accessibility4: 47 / 17
        case .accessibility5: 53 / 17
        @unknown default: 1
        }
    }
}

struct TextSizing: Equatable {
    var type: DynamicTypeSize
    var terminal: TerminalLook.Size
}

extension View {
    /// Sizing only (no theme font design, colour scheme or background): for the content of
    /// a sheet, popover or cover, with what its presenter resolved.
    @ViewBuilder
    func carryingTextSize(_ sizing: TextSizing?) -> some View {
        if let sizing {
            dynamicTypeSize(sizing.type)
                .environment(\.textSizing, sizing)
                .environment(\.terminalFont, sizing.terminal.font)
                .environment(\.terminalTextSize, sizing.terminal)
        } else {
            self
        }
    }
}

private struct AppThemeAppearance: ViewModifier {
    @Environment(\.dynamicTypeSize) private var typeSize
    @AppStorage(AppTextSize.key) private var textSize = AppTextSize.defaultValue
    @AppStorage(TerminalLook.sizeKey) private var terminalSize = TerminalLook.Size.standard

    func body(content: Content) -> some View {
        let theme = Theme.selected
        let stepped = AppTheme.typeSize(typeSize, code: theme.isCode, phone: AppTheme.isPhone,
                                        step: textSize.rawValue)
        content
            .carryingTextSize(TextSizing(type: stepped, terminal: terminalSize))
            .fontDesign(theme.isCode ? Theme.settings.interfaceFont.rootDesign : nil)
            .preferredColorScheme(Theme.codeAlwaysDark ? .dark : nil)
            .background {
                if theme.isCode { Theme.canvas.ignoresSafeArea() }
            }
            #if DEBUG
            // UI test of safe mode: the process dies with the theme set up.
            .onAppear {
                guard ProcessInfo.processInfo.environment["STYR_CRASH_IN_THEME"] == "1" else { return }
                DispatchQueue.main.asyncAfter(deadline: .now() + 1) { exit(1) }
            }
            #endif
    }
}

enum ConversationStyle: String, CaseIterable, Identifiable {
    case chat = "Chat", terminal = "Terminal"
    static let key = "conversationStyle"
    static let workbenchKey = "workbenchTerminalDefault"
    var id: String { rawValue }

    /// Until a style is chosen: what the older "Terminal look" switch said, which
    /// was on unless turned off. Without this, everyone who had it on was
    /// switched to Chat (a different font) when the style replaced the switch.
    static var defaultValue: ConversationStyle {
        let legacy = UserDefaults.standard.object(forKey: "terminalLook") as? Bool ?? true
        return legacy ? .terminal : .chat
    }
}

extension EnvironmentValues {
    @Entry var inWorkbench = false
    @Entry var terminalAccent = Theme.textPrimary
}

enum TerminalLook {
    static let sizeKey = "terminalTextSize"

    /// The text sizes Settings offers, each following the system's text size.
    enum Size: String, CaseIterable, Identifiable {
        case smallest, small, medium, large
        var id: String { rawValue }

        /// The phone has less room: smaller text by default.
        static var standard: Size {
            #if targetEnvironment(macCatalyst) || os(macOS)
            .large
            #else
            .small
            #endif
        }

        var label: String {
            switch self {
            case .smallest: "Smallest"
            case .small: "Small"
            case .medium: "Medium"
            case .large: "Large"
            }
        }

        var font: Font {
            let style: Font.TextStyle = switch self {
            case .smallest: .caption
            case .small: .footnote
            case .medium: .subheadline
            case .large: .callout
            }
            return .system(style, design: .monospaced)
        }

        #if canImport(UIKit)
        var uiFont: UIFont { uiFont(typeSize: nil) }

        /// At the text size the SwiftUI view is drawn at (the app's step on top of the system's).
        func uiFont(typeSize: DynamicTypeSize?) -> UIFont {
            let traits = typeSize.map { UITraitCollection(preferredContentSizeCategory: UIContentSizeCategory($0)) }
            let style: UIFont.TextStyle = switch self {
            case .smallest: .caption1
            case .small: .footnote
            case .medium: .subheadline
            case .large: .callout
            }
            let font = UIFont.preferredFont(forTextStyle: style, compatibleWith: traits)
            return font.fontDescriptor.withDesign(.monospaced).map { UIFont(descriptor: $0, size: 0) } ?? font
        }
        #endif

        #if os(macOS)
        /// AppKit has no Dynamic Type: the style's size, scaled by the app's step.
        func nsFont(typeSize: DynamicTypeSize?) -> NSFont {
            let style: NSFont.TextStyle = switch self {
            case .smallest: .caption1
            case .small: .footnote
            case .medium: .subheadline
            case .large: .callout
            }
            let base = NSFont.preferredFont(forTextStyle: style)
            return .monospacedSystemFont(ofSize: base.pointSize * (typeSize?.macScale ?? 1), weight: .regular)
        }
        #endif
    }

    static func prompt(_ agent: AgentKind) -> String { "❯" }

    static func toolLine(_ tool: ToolInfo, title: String, counts: (Int, Int)? = nil) -> String {
        let path = tool.input["file_path"]?.string ?? tool.input["path"]?.string
        // Keep the title's relative path when it has already been shortened by cwd.
        let stripped = ["Read ", "Edit ", "Write "].first { title.hasPrefix($0) }
            .map { String(title.dropFirst($0.count)) } ?? title
        let target = stripped.isEmpty ? (path ?? title) : stripped
        switch tool.kind {
        case .execute: return "$ " + title
        case .edit:
            let suffix = counts.map { " (+\($0.0) −\($0.1))" } ?? ""
            return "✎ edit " + target + suffix
        case .read: return "↳ read " + target
        default: return "↳ " + tool.kind.rawValue + " " + title
        }
    }

    struct Fold: Equatable {
        let head: String
        let tail: String
        let hidden: Int

        init(_ text: String, edge: Int = 3) {
            var lines = text.split(omittingEmptySubsequences: false, whereSeparator: \.isNewline).map(String.init)
            // A final newline terminates the last line; internal empty lines matter.
            if lines.last == "" { lines.removeLast() }
            let edge = max(1, edge)
            hidden = max(0, lines.count - edge * 2)
            head = (hidden > 0 ? Array(lines.prefix(edge)) : lines).joined(separator: "\n")
            tail = hidden > 0 ? lines.suffix(edge).joined(separator: "\n") : ""
        }
    }
}

/// A thin rule and a timestamp at the beginning of each prompt/turn.
struct TerminalTurn: View {
    let at: Date
    @Environment(\.terminalFont) private var font
    var body: some View {
        HStack(spacing: 8) {
            Rectangle().fill(Theme.hairline).frame(height: 1)
            Text(at, format: .dateTime.hour().minute())
                .foregroundStyle(Theme.textSecondary)
        }
        .font(font)
        .padding(.top, 6)
    }
}

struct TerminalCursor: View {
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @Environment(\.terminalFont) private var font
    let agent: AgentKind
    var body: some View {
        Text("▌")
            .font(font)
            .foregroundStyle(Theme.color(for: agent))
            .modifier(Blink(enabled: !reduceMotion))
            .accessibilityLabel("Agent working")
    }

    private struct Blink: ViewModifier {
        let enabled: Bool
        @State private var visible = true
        func body(content: Content) -> some View {
            content.opacity(visible ? 1 : 0)
                .task(id: enabled) {
                    visible = true
                    guard enabled else { return }
                    while !Task.isCancelled {
                        do { try await Task.sleep(for: .milliseconds(650)) } catch { break }
                        visible.toggle()
                    }
                }
        }
    }
}

struct TerminalUserRow: View {
    @Environment(\.terminalFont) private var terminalFont
    let text: String
    let files: [String]?
    let fromPhone: Bool
    let agent: AgentKind

    var body: some View {
        VStack(alignment: .leading, spacing: 3) {
            if let files, !files.isEmpty {
                #if os(macOS)
                ForEach(files, id: \.self) { Text("↳ " + $0).foregroundStyle(Theme.textSecondary) }
                #else
                AttachedFilesRow(files: files)
                #endif
            }
            HStack(alignment: .firstTextBaseline, spacing: 6) {
                Text(Theme.selected.isCode ? "$" : "❯").bold()
                Text(text).textSelection(.enabled)
            }
            .foregroundStyle(Theme.selected.isCode ? Theme.ownMessage : Theme.color(for: agent))
            .frame(maxWidth: .infinity, alignment: .leading)
        }
        .font(terminalFont)
    }
}

#if !os(macOS)
struct TerminalReplyRow: View {
    let id: String
    let raw: String
    let agent: AgentKind
    let isLatest: Bool
    var quoteDrafts: ComposerDrafts? = nil
    var followUpReady = false
    var liveReply: SessionTimeline.LiveReply? = nil

    var body: some View {
        ReplyView(id: id, raw: raw, agent: agent, isLatest: isLatest, quoteDrafts: quoteDrafts,
                  followUpReady: followUpReady, liveReply: liveReply)
    }
}
#endif

struct TerminalToolRow: View {
    @Environment(\.terminalFont) private var terminalFont
    #if !os(macOS)
    @Environment(\.restoreConversationFocus) private var restoreFocus
    #endif
    let item: ToolItem
    let cwd: String?
    let agent: AgentKind
    @State private var expanded = false
    @State private var open = false

    private var title: String {
        #if os(macOS)
        MacHelpers.displayTitle(item.tool, cwd: cwd)
        #else
        displayTitle(item.tool, cwd: cwd)
        #endif
    }

    var body: some View {
        let diffs: [FileDiff]? = {
            guard item.tool.kind == .edit else { return nil }
            if let parsed = FileDiff.from(item.tool) { return parsed }
            if case .diff(let path, let diff) = item.output {
                return [FileDiff(path: path, lines: FileDiff.unified(diff))]
            }
            return nil
        }()
        let counts = diffs.map { ($0.reduce(0) { $0 + $1.added }, $0.reduce(0) { $0 + $1.removed }) }
        let target = diffs.flatMap { $0.isEmpty ? nil : $0.map(\.path).joined(separator: ", ") }
            .map { path in cwd.map { path.replacingOccurrences(of: $0 + "/", with: "") } ?? path } ?? title
        VStack(alignment: .leading, spacing: 2) {
            Text(TerminalLook.toolLine(item.tool, title: target, counts: counts))
                .fontWeight(.semibold)
                .foregroundStyle(item.status == .failed ? Theme.error : Theme.textPrimary)
                .textSelection(.enabled)
                #if !os(macOS)
                .contextMenu { Button("Open details") { open = true } }
                #endif
            if let output = item.output {
                let text = output.displayText
                let folded = TerminalLook.Fold(text)
                VStack(alignment: .leading, spacing: 2) {
                    if expanded { Text(text).textSelection(.enabled) }
                    else {
                        Text(folded.head).textSelection(.enabled)
                        if folded.hidden > 0 {
                            Button("… \(folded.hidden) lines") { expanded = true }
                                .buttonStyle(.plain)
                                .foregroundStyle(Theme.textSecondary)
                                .accessibilityHint("Expand output")
                            Text(folded.tail).textSelection(.enabled)
                        }
                    }
                    if expanded && folded.hidden > 0 {
                        Button("Collapse output") { expanded = false }
                            .buttonStyle(.plain).foregroundStyle(Theme.textSecondary)
                    }
                }
                .padding(.leading, 8)
                .overlay(alignment: .leading) { Rectangle().fill(Theme.hairline).frame(width: 1) }
                .foregroundStyle(item.status == .failed ? Theme.error : Theme.textSecondary)
            }
        }
        .font(terminalFont)
        .frame(maxWidth: .infinity, alignment: .leading)
        #if !os(macOS)
        .waitingSheet(isPresented: $open, onDismiss: { restoreFocus() }) { ToolDetailView(item: item, title: title) }
        #endif
    }
}

enum TextFirst {
    static let key = "textFirst"
    static let defaultOn = true
}
