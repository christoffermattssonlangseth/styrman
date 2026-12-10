import SwiftUI
#if canImport(UIKit)
import UIKit
#endif

/// A message box that grows with its text: a vertical `TextField` on the phone and
/// iPad. In the Mac app it's its own text view, because there SwiftUI's can lock up
/// the app: when the app changes the text itself (Return sends and takes the line
/// break back out, sending clears the box) and the box had scrolled, the text view
/// re-hit-tests the pointer in the middle of SwiftUI's update, and the update starts
/// over forever (an AttributeGraph cycle; the app hung for a minute at a time).
/// Here the app's changes reach the text view after the update instead.
struct MessageField: View {
    @Environment(\.terminalLook) private var terminal
    @Environment(\.terminalFont) private var terminalFont
    let placeholder: String
    @Binding var text: String
    var lines: ClosedRange<Int> = 1...5
    var style: Font.TextStyle = .body
    var focus: FocusState<Bool>.Binding? = nil
    /// The Mac: Return without Shift or Option calls this instead of starting a line.
    var onReturn: (() -> Void)? = nil

    var body: some View {
        #if targetEnvironment(macCatalyst)
        MacMessageText(text: $text, lines: lines, style: style, terminal: terminal, focus: focus, onReturn: onReturn)
            .overlay(alignment: .topLeading) {
                if text.isEmpty {
                    Text(placeholder)
                        .font(terminal ? terminalFont : .system(style))
                        .foregroundStyle(Theme.textSecondary)
                        .lineLimit(1)
                        .allowsHitTesting(false)
                }
            }
        #else
        let field = TextField(placeholder, text: $text, axis: .vertical)
            .textFieldStyle(.plain)
            .font(terminal ? terminalFont : .system(style))
            .foregroundStyle(Theme.textPrimary)
            .lineLimit(lines)
        if let focus { field.focused(focus) } else { field }
        #endif
    }
}

#if targetEnvironment(macCatalyst)
private struct MacMessageText: UIViewRepresentable {
    @Binding var text: String
    let lines: ClosedRange<Int>
    let style: Font.TextStyle
    let terminal: Bool
    let focus: FocusState<Bool>.Binding?
    let onReturn: (() -> Void)?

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

    private var inputFont: UIFont {
        let base = UIFont.preferredFont(forTextStyle: uiStyle)
        return terminal ? UIFont.monospacedSystemFont(ofSize: base.pointSize, weight: .regular) : base
    }

    func makeCoordinator() -> Coordinator { Coordinator(self) }

    func makeUIView(context: Context) -> UITextView {
        let view = UITextView()
        view.delegate = context.coordinator
        view.backgroundColor = .clear
        view.font = inputFont
        view.adjustsFontForContentSizeCategory = true
        view.textColor = UIColor(Theme.textPrimary)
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
        if view.font != inputFont { view.font = inputFont }
        view.isEditable = context.environment.isEnabled
        view.isSelectable = context.environment.isEnabled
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
        let measured = (text.isEmpty ? " " : text.hasSuffix("\n") ? text + " " : text) as NSString
        let height = measured.boundingRect(
            with: CGSize(width: width, height: .greatestFiniteMagnitude),
            options: [.usesLineFragmentOrigin, .usesFontLeading],
            attributes: [.font: font], context: nil
        ).height
        let line = font.lineHeight
        let clamped = min(max(ceil(height), line * CGFloat(lines.lowerBound)), line * CGFloat(lines.upperBound))
        return CGSize(width: width, height: ceil(clamped))
    }

    final class Coordinator: NSObject, UITextViewDelegate {
        var parent: MacMessageText
        var wantedFocus = false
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

        func textViewDidChange(_ view: UITextView) {
            if parent.text != view.text { parent.text = view.text }
        }

        func textView(_ view: UITextView, shouldChangeTextIn range: NSRange, replacementText typed: String) -> Bool {
            guard typed == "\n", let onReturn = parent.onReturn, !ReturnKey.newLineHeld else { return true }
            onReturn()
            return false
        }
    }
}
#endif
