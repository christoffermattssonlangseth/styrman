import SwiftUI
import GameController
import Observation
#if canImport(UIKit)
import UIKit
#endif

/// The field observes the full draft. The composer controls only need to know
/// when sending, preparing a follow-up, or keyboard navigation becomes available.
@MainActor @Observable
final class ComposerInput {
    var text = "" {
        didSet {
            let content: Content
            if text.isEmpty {
                content = .empty
            } else if text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                content = .whitespace
            } else {
                content = .text
            }
            if self.content != content { self.content = content }
        }
    }

    enum Content: Equatable {
        case empty, whitespace, text
    }

    private(set) var content: Content = .empty
}

/// Construct the text binding and observe changes for draft persistence here so
/// neither operation makes the surrounding composer depend on every character.
struct ComposerDraftField<Field: View>: View {
    let input: ComposerInput
    let drafts: ComposerDrafts
    let sessionId: String
    @ViewBuilder let field: (Binding<String>) -> Field

    var body: some View {
        @Bindable var input = input
        field($input.text)
            .onChange(of: input.text) { _, text in drafts.saveText(text, for: sessionId) }
    }
}

/// A message box that grows with its text: a vertical `TextField` on the phone and
/// iPad without a hardware keyboard. With a hardware keyboard its own text view
/// handles agent shortcuts before the normal caret movement. On the Mac, SwiftUI
/// text fields can also lock up
/// the app: when the app changes the text itself (Return sends and takes the line
/// break back out, sending clears the box) and the box had scrolled, the text view
/// re-hit-tests the pointer in the middle of SwiftUI's update, and the update starts
/// over forever (an AttributeGraph cycle; the app hung for a minute at a time).
/// Here the app's changes reach the text view after the update instead.
struct MessageField: View {
    @Environment(\.terminalLook) private var terminal
    @Environment(\.terminalFont) private var terminalFont
    @Environment(\.isEnabled) private var enabled
    let placeholder: String
    @Binding var text: String
    var lines: ClosedRange<Int> = 1...5
    var style: Font.TextStyle = .body
    var focus: FocusState<Bool>.Binding? = nil
    /// The Mac: Return without Shift or Option calls this instead of starting a line.
    var onReturn: (() -> Void)? = nil
    var autoFocusRequest = 0
    var isComposer = false
    var inputFocused: Binding<Bool>? = nil
    var previousAgent: (() -> Void)? = nil
    var nextAgent: (() -> Void)? = nil
    var codePrompt = false
    /// Code's prompt, cursor and caret colour (the agent's); green without one.
    var promptTint: Color? = nil
    @State private var hardwareKeyboard = GCKeyboard.coalesced != nil
    @State private var nativeFocused = false
    @FocusState private var localFocus: Bool

    private var showsCodePrompt: Bool { codePrompt && Theme.selected.isCode }

    private var usesNativeField: Bool {
        #if targetEnvironment(macCatalyst)
        true
        #else
        isComposer && hardwareKeyboard
        #endif
    }

    private var showsCursor: Bool {
        showsCodePrompt && enabled && text.isEmpty &&
            (usesNativeField ? nativeFocused : (focus?.wrappedValue ?? localFocus))
    }

    static var otherTextInputFocused: Bool {
        UIApplication.shared.connectedScenes.compactMap { $0 as? UIWindowScene }
            .flatMap(\.windows).filter(\.isKeyWindow)
            .contains { window in
                guard let responder = firstResponder(in: window) else { return false }
                return responder is UITextInput && (responder as? AgentMessageTextView)?.isComposer != true
            }
    }

    private static func firstResponder(in view: UIView) -> UIView? {
        if view.isFirstResponder { return view }
        return view.subviews.lazy.compactMap { firstResponder(in: $0) }.first
    }

    var body: some View {
        Group {
            if showsCodePrompt {
                HStack(alignment: .top, spacing: 4) {
                    Text(">")
                        .font(terminal ? terminalFont : .system(style, design: .monospaced))
                        .foregroundStyle(promptTint ?? Theme.Palette.accent.code)
                        .accessibilityHidden(true)
                    field.overlay(alignment: .topLeading) {
                        if showsCursor {
                            CodeBlockCursor(color: promptTint)
                                .font(terminal ? terminalFont : .system(style, design: .monospaced))
                        }
                    }
                }
            } else {
                field
            }
        }
    }

    @ViewBuilder private var field: some View {
        #if targetEnvironment(macCatalyst)
        nativeField
        #else
        Group {
            if usesNativeField { nativeField } else { swiftUIField }
        }
        .onReceive(NotificationCenter.default.publisher(for: .GCKeyboardDidConnect)) { _ in hardwareKeyboard = true }
        .onReceive(NotificationCenter.default.publisher(for: .GCKeyboardDidDisconnect)) { _ in hardwareKeyboard = GCKeyboard.coalesced != nil }
        #endif
    }

    private var nativeField: some View {
        MacMessageText(text: $text, lines: lines, style: style, terminal: terminal, theme: Theme.selected, focus: focus, onReturn: onReturn, autoFocusRequest: autoFocusRequest, isComposer: isComposer, inputFocused: inputFocused, nativeFocused: codePrompt ? $nativeFocused : nil, hidesCaret: showsCursor, textTint: showsCodePrompt ? promptTint : nil, previousAgent: previousAgent, nextAgent: nextAgent)
            .overlay(alignment: .topLeading) {
                if text.isEmpty && !showsCursor {
                    Text(placeholder)
                        .font(terminal ? terminalFont : .system(style))
                        .foregroundStyle(Theme.textSecondary)
                        .lineLimit(1)
                        .allowsHitTesting(false)
                }
            }
    }

    @ViewBuilder private var swiftUIField: some View {
        let entry = TextField(placeholder, text: $text, prompt: showsCursor ? Text("") : nil, axis: .vertical)
            .textFieldStyle(.plain)
            .font(terminal ? terminalFont : .system(style))
            .foregroundStyle(Theme.agentHint(Theme.textPrimary, promptTint, by: 0.15))
            .lineLimit(lines)
        let styledEntry = Group {
            if showsCodePrompt { entry.tint(showsCursor ? .clear : (promptTint ?? Theme.Palette.accent.code)) }
            else { entry }
        }
        if let focus {
            styledEntry.focused(focus)
                .onKeyPress(keys: [.leftArrow, .rightArrow], phases: .down) { press in
                    guard press.modifiers == .command || press.modifiers == [.command, .option],
                          AgentNavigation.shouldSwitch(text: text, forced: press.modifiers.contains(.option)),
                          let action = press.key == .leftArrow ? previousAgent : nextAgent else { return .ignored }
                    action()
                    return .handled
                }
        } else if showsCodePrompt {
            styledEntry.focused($localFocus)
        } else {
            styledEntry
        }
    }
}

private final class AgentMessageTextView: UITextView {
    var previousAgent: (() -> Void)?
    var nextAgent: (() -> Void)?
    var isComposer = false

    override var keyCommands: [UIKeyCommand]? {
        var commands: [UIKeyCommand] = []
        for (input, action) in [(UIKeyCommand.inputLeftArrow, previousAgent), (UIKeyCommand.inputRightArrow, nextAgent)] {
            guard action != nil else { continue }
            for flags in [UIKeyModifierFlags.command, [.command, .alternate]] {
                guard AgentNavigation.shouldSwitch(text: text ?? "", forced: flags.contains(.alternate)) else { continue }
                let command = UIKeyCommand(input: input, modifierFlags: flags, action: #selector(switchAgent(_:)))
                command.discoverabilityTitle = input == UIKeyCommand.inputLeftArrow ? "Previous Agent" : "Next Agent"
                command.wantsPriorityOverSystemBehavior = true
                commands.append(command)
            }
        }
        return commands + (super.keyCommands ?? [])
    }

    @objc private func switchAgent(_ command: UIKeyCommand) {
        guard AgentNavigation.shouldSwitch(text: text ?? "", forced: command.modifierFlags.contains(.alternate)) else { return }
        (command.input == UIKeyCommand.inputLeftArrow ? previousAgent : nextAgent)?()
    }
}

private struct MacMessageText: UIViewRepresentable {
    @Binding var text: String
    let lines: ClosedRange<Int>
    let style: Font.TextStyle
    let terminal: Bool
    let theme: AppTheme
    let focus: FocusState<Bool>.Binding?
    let onReturn: (() -> Void)?
    let autoFocusRequest: Int
    let isComposer: Bool
    let inputFocused: Binding<Bool>?
    let nativeFocused: Binding<Bool>?
    let hidesCaret: Bool
    let textTint: Color?
    let previousAgent: (() -> Void)?
    let nextAgent: (() -> Void)?

    private var uiStyle: UIFont.TextStyle {
        switch style {
        case .largeTitle: .largeTitle
        case .title: .title1
        case .title2: .title2
        case .title3: .title3
        case .headline: .headline
        case .subheadline: .subheadline
        case .callout: .callout
        case .footnote: .footnote
        case .caption: .caption1
        case .caption2: .caption2
        default: .body
        }
    }

    @Environment(\.dynamicTypeSize) private var typeSize
    @Environment(\.terminalTextSize) private var terminalSize

    /// At the size the SwiftUI field is drawn at: the conversation size when terminal,
    /// the app's step on top of the system's otherwise.
    private var inputFont: UIFont {
        let traits = UITraitCollection(preferredContentSizeCategory: UIContentSizeCategory(typeSize))
        if terminal { return terminalSize.uiFont(typeSize: typeSize) }
        let base = UIFont.preferredFont(forTextStyle: uiStyle, compatibleWith: traits)
        return theme.isCode ? UIFont.monospacedSystemFont(ofSize: base.pointSize, weight: .regular) : base
    }

    func makeCoordinator() -> Coordinator { Coordinator(self) }

    func makeUIView(context: Context) -> UITextView {
        let view = AgentMessageTextView()
        view.delegate = context.coordinator
        view.backgroundColor = .clear
        view.font = inputFont
        view.adjustsFontForContentSizeCategory = true
        view.textColor = UIColor(Theme.agentHint(Theme.Palette.textPrimary.color(in: theme), textTint, by: 0.15))
        view.textContainerInset = .zero
        view.textContainer.lineFragmentPadding = 0
        view.isScrollEnabled = true
        view.text = text
        view.setContentHuggingPriority(.defaultLow, for: .horizontal)
        view.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
        return view
    }

    func updateUIView(_ view: UITextView, context: Context) {
        let coordinator = context.coordinator
        coordinator.parent = self
        let font = inputFont
        if view.font != font { view.font = font }
        let color = UIColor(Theme.agentHint(Theme.Palette.textPrimary.color(in: theme), textTint, by: 0.15))
        if view.textColor != color { view.textColor = color }
        let tint: UIColor? = hidesCaret ? .clear : nil
        if coordinator.hidesCaret != hidesCaret {
            view.tintColor = tint
            coordinator.hidesCaret = hidesCaret
        }
        if let agentView = view as? AgentMessageTextView {
            agentView.previousAgent = previousAgent
            agentView.nextAgent = nextAgent
            agentView.isComposer = isComposer
        }
        if autoFocusRequest != coordinator.autoFocusRequest {
            coordinator.autoFocusRequest = autoFocusRequest
            coordinator.later { coordinator in
                guard coordinator.parent.autoFocusRequest == autoFocusRequest, view.window?.isKeyWindow == true,
                      view.isEditable, !MessageField.otherTextInputFocused else { return }
                // A sheet can keep the underlying conversation mounted.
                var top = view.window?.rootViewController
                while let presented = top?.presentedViewController, !presented.isBeingDismissed { top = presented }
                if let top, let topView = top.viewIfLoaded, !view.isDescendant(of: topView) { return }
                view.becomeFirstResponder()
            }
        }
        let enabled = context.environment.isEnabled
        if view.isEditable != enabled { view.isEditable = enabled }
        if view.isSelectable != enabled { view.isSelectable = enabled }
        // Never inside SwiftUI's update: see MessageField.
        if view.text != text { coordinator.later { $0.apply(to: view) } }
        // The app asking for focus (a tap on the box, a prefill) puts the cursor here.
        // Only a change to true counts: SwiftUI resets a FocusState no SwiftUI field is
        // bound to, and following it back to false took the keyboard away as you typed.
        let wanted = focus?.wrappedValue ?? false
        if wanted, !coordinator.wantedFocus, !view.isFirstResponder {
            coordinator.later { _ in view.becomeFirstResponder() }
        }
        coordinator.wantedFocus = wanted
    }

    /// As tall as its text, between the line limits; it scrolls past the top one.
    func sizeThatFits(_ proposal: ProposedViewSize, uiView view: UITextView, context: Context) -> CGSize? {
        let width = proposal.width ?? 320
        guard width > 0, width.isFinite else { return nil }
        let font = view.font ?? UIFont.preferredFont(forTextStyle: uiStyle)
        return context.coordinator.sizing.size(text: text, width: width, font: font, lines: lines)
    }

    final class Coordinator: NSObject, UITextViewDelegate {
        var parent: MacMessageText
        var wantedFocus = false
        var autoFocusRequest = 0
        var hidesCaret = false
        var sizing = MessageFieldSizing()
        init(_ parent: MacMessageText) { self.parent = parent }

        func later(_ work: @escaping (Coordinator) -> Void) {
            DispatchQueue.main.async { [weak self] in if let self { work(self) } }
        }

        /// The binding's text as it is now (it may have moved on since the update).
        func apply(to view: UITextView) {
            let text = parent.text
            guard view.text != text else { return }
            view.text = text
            let end = NSRange(location: (text as NSString).length, length: 0)
            view.selectedRange = end
            view.scrollRangeToVisible(end)
        }

        func textViewDidBeginEditing(_ view: UITextView) {
            later {
                $0.parent.inputFocused?.wrappedValue = true
                $0.parent.nativeFocused?.wrappedValue = true
            }
        }

        func textViewDidEndEditing(_ view: UITextView) {
            later {
                $0.parent.inputFocused?.wrappedValue = false
                $0.parent.nativeFocused?.wrappedValue = false
            }
        }

        func textViewDidChange(_ view: UITextView) {
            if parent.text != view.text { parent.text = view.text }
        }

        func textView(_ view: UITextView, shouldChangeTextIn range: NSRange, replacementText typed: String) -> Bool {
            #if targetEnvironment(macCatalyst)
            guard typed == "\n", let onReturn = parent.onReturn, !ReturnKey.newLineHeld else { return true }
            onReturn()
            return false
            #else
            return true
            #endif
        }
    }
}

/// SwiftUI can propose the same width more than once during an update, including
/// when the conversation changes underneath the composer.
struct MessageFieldSizing {
    private var measurement: (text: String, font: UIFont, lines: ClosedRange<Int>)?
    private var sizes: [CGFloat: CGSize] = [:]

    mutating func size(text: String, width: CGFloat, font: UIFont, lines: ClosedRange<Int>) -> CGSize {
        if measurement?.text != text || measurement?.font != font || measurement?.lines != lines {
            measurement = (text, font, lines)
            sizes.removeAll(keepingCapacity: true)
        }
        if let size = sizes[width] { return size }

        let measured = (text.isEmpty ? " " : text.hasSuffix("\n") ? text + " " : text) as NSString
        let height = measured.boundingRect(
            with: CGSize(width: width, height: .greatestFiniteMagnitude),
            options: [.usesLineFragmentOrigin, .usesFontLeading],
            attributes: [.font: font], context: nil
        ).height
        let line = font.lineHeight
        let clamped = min(max(ceil(height), line * CGFloat(lines.lowerBound)), line * CGFloat(lines.upperBound))
        let size = CGSize(width: width, height: ceil(clamped))
        sizes[width] = size
        return size
    }
}
