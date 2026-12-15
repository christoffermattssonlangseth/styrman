// A reply's text with its tables drawn as tables (inline Markdown has none).

import SwiftUI
#if os(macOS)
import AppKit
#endif

struct ReplyText: View {
    private let raw: String
    private let selectable: Bool
    private let preview: Prepared?
    private let revealed: Int?
    private let onQuote: ((String) -> Void)?
    @Environment(\.terminalLook) private var terminal
    @Environment(\.terminalFont) private var terminalFont
    /// Set by a session's conversation: code blocks offer "Run in terminal" there.
    @Environment(\.codeRunSession) private var codeRunSession
    @Environment(DaemonConnection.self) private var connection: DaemonConnection?
    @State private var codeChoice: String?
    @AppStorage(ReplyFont.key) private var replyFont = ReplyFont.defaultValue

    init(raw: String, selectable: Bool = false, onQuote: ((String) -> Void)? = nil) {
        self.raw = raw
        self.selectable = selectable
        self.onQuote = onQuote
        preview = nil
        revealed = nil
    }

    init(preview: Prepared, revealed: Int?) {
        raw = ""
        selectable = false
        onQuote = nil
        self.preview = preview
        self.revealed = revealed
    }

    var body: some View {
        let prepared = preview ?? Self.prepared(raw, terminal: terminal)
        let blocks = revealed.map(prepared.prefix) ?? prepared.blocks
        #if targetEnvironment(macCatalyst) || os(macOS)
        if let onQuote {
            ReplyQuoteMenu(content: replyBlocks(blocks), text: { prepared.plainText }, onQuote: onQuote)
        } else {
            replyBlocks(blocks)
        }
        #else
        replyBlocks(blocks, quoteReply: onQuote.map { quote in
            { quote(prepared.plainText) }
        })
        #endif
    }

    static func quoteText(_ raw: String, terminal: Bool) -> String {
        prepared(raw, terminal: terminal).plainText
    }

    private func replyBlocks(_ blocks: [Block], quoteReply: (() -> Void)? = nil) -> some View {
        VStack(alignment: .leading, spacing: terminal ? 3 : 10) {
            ForEach(Array(blocks.enumerated()), id: \.offset) { _, block in
                switch block {
                case .text(let text) where terminal:
                    Text(text).font(terminalFont).lineSpacing(0)
                        .foregroundStyle(Theme.textPrimary)
                        .textSelection(.enabled)
                        .frame(maxWidth: .infinity, alignment: .leading)
                case .text(let text) where selectable:
                    #if targetEnvironment(macCatalyst) || os(macOS)
                    // The Mac: SwiftUI's text selects ranges there, and a UIKit text
                    // view per reply made opening a session stall (~0.3 s for 30).
                    Text(text).font(replyFont.font).lineSpacing(3)
                        .foregroundStyle(Theme.textPrimary)
                        .textSelection(.enabled)
                        .frame(maxWidth: .infinity, alignment: .leading)
                    #else
                    InlineSelectableText(text: text, replyFont: replyFont,
                                         quoteReply: quoteReply, quoteSelection: onQuote)
                    #endif
                case .text(let text):
                    #if targetEnvironment(macCatalyst) || os(macOS)
                    Text(text).font(replyFont.font).lineSpacing(3)
                        .foregroundStyle(Theme.textPrimary)
                        .textSelection(.enabled)
                        .frame(maxWidth: .infinity, alignment: .leading)
                    #else
                    Text(text).font(replyFont.font).lineSpacing(3)
                        .foregroundStyle(Theme.textPrimary)
                        .frame(maxWidth: .infinity, alignment: .leading)
                    #endif
                case .code(let code) where terminal:
                    Text(code).font(terminalFont).lineSpacing(0)
                        .foregroundStyle(Theme.textPrimary)
                        .textSelection(.enabled)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .padding(.vertical, 6)
                        .padding(.horizontal, 10)
                        .background(Theme.codeBlockFill)
                        .overlay(alignment: .leading) { Rectangle().fill(Theme.codeBlockBorder).frame(width: 3) }
                        .modifier(CodeActions(code: code, choice: $codeChoice, canRun: canRun, run: run))
                case .code(let code):
                    ScrollView(.horizontal, showsIndicators: false) {
                        Text(code)
                            .font(Self.codeFont)
                            .foregroundStyle(Theme.textPrimary)
                            .textSelection(.enabled)
                            .fixedSize(horizontal: true, vertical: false)
                    }
                    .padding(12)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .background(Theme.codeBlockFill, in: RoundedRectangle(cornerRadius: Theme.Radius.control, style: .continuous))
                    .overlay {
                        RoundedRectangle(cornerRadius: Theme.Radius.control, style: .continuous)
                            .strokeBorder(Theme.codeBlockBorder, lineWidth: 1)
                    }
                    .modifier(CodeActions(code: code, choice: $codeChoice, canRun: canRun, run: run))
                case .table(let header, let rows, let widths):
                    TableBlock(header: header, rows: rows, widths: widths)
                }
            }
        }
    }

    private var canRun: Bool { codeRunSession != nil && connection != nil }

    private func run(_ code: String) {
        guard let session = codeRunSession, let connection else { return }
        connection.codeRun = .init(session: session, text: code)
    }

    /// Code in replies: a size up on the Mac, where footnote text is small.
    private static var codeFont: Font {
        #if targetEnvironment(macCatalyst) || os(macOS)
        .system(.callout, design: .monospaced)
        #else
        .system(.footnote, design: .monospaced)
        #endif
    }

    fileprivate enum Block {
        case text(AttributedString)
        case code(String)
        case table(header: [AttributedString], rows: [[AttributedString]], widths: [Int])
    }

    final class Prepared {
        fileprivate let blocks: [Block]
        private let lengths: [Int]
        let count: Int

        fileprivate init(_ blocks: [Block], lengths: [Int]) {
            self.blocks = blocks
            self.lengths = lengths
            count = lengths.reduce(0, +)
        }

        fileprivate var plainText: String {
            blocks.map { block in
                switch block {
                case .text(let text): String(text.characters)
                case .code(let code): code
                case .table(let header, let rows, _):
                    ([header] + rows).map { row in
                        row.map { String($0.characters) }.joined(separator: "\t")
                    }.joined(separator: "\n")
                }
            }.joined(separator: "\n\n")
        }

        fileprivate var hasTable: Bool {
            blocks.contains { if case .table = $0 { true } else { false } }
        }

        /// Reveal parsed text and table rows without parsing partial Markdown.
        fileprivate func prefix(_ count: Int) -> [Block] {
            var remaining = count
            var visible: [Block] = []
            for (block, length) in zip(blocks, lengths) {
                guard remaining > 0 else { break }
                if remaining >= length {
                    visible.append(block)
                } else {
                    switch block {
                    case .text(let text):
                        let end = text.characters.index(text.startIndex, offsetBy: min(remaining, text.characters.count))
                        visible.append(.text(AttributedString(text[..<end])))
                    case .code(let code):
                        visible.append(.code(String(code.prefix(remaining))))
                    case .table(let header, let rows, let widths):
                        let rowsShown = rows.count * remaining / length
                        visible.append(.table(header: header, rows: Array(rows.prefix(rowsShown)), widths: widths))
                    }
                }
                remaining -= length
            }
            return visible
        }
    }

    // Keep parsed messages available when scrolling back, with a bound on retained text.
    private static let cache: NSCache<NSString, Prepared> = {
        let cache = NSCache<NSString, Prepared>()
        cache.countLimit = 256
        cache.totalCostLimit = 2 * 1024 * 1024
        return cache
    }()

    private static func prepared(_ raw: String, terminal: Bool = false) -> Prepared {
        let key = ((terminal ? "terminal:" : "chat:") + raw) as NSString
        if let cached = cache.object(forKey: key) { return cached }
        let parsed = ReplyMarkdown.blocks(raw)
        var lengths: [Int] = []
        var blocks: [Block] = []
        for block in parsed {
            switch block {
            case .text(let text):
                if text.contains("```") {
                    for part in fenceParts(text) {
                        switch part {
                        case .prose(let p):
                            let trimmed = p.trimmingCharacters(in: .whitespacesAndNewlines)
                            guard !trimmed.isEmpty else { continue }
                            let formatted = inlineProse(terminal ? terminalProse(trimmed) : trimmed)
                            lengths.append(formatted.characters.count)
                            blocks.append(.text(formatted))
                        case .code(let c):
                            lengths.append(c.count)
                            blocks.append(.code(c))
                        }
                    }
                } else {
                    let formatted = inlineProse(terminal ? terminalProse(text) : text)
                    lengths.append(formatted.characters.count)
                    blocks.append(.text(formatted))
                }
            case .table(let header, let rows):
                var length = header.reduce(1) { $0 + $1.count + 3 }
                var widths = header.map(\.count)
                for row in rows {
                    for (column, cell) in row.enumerated() {
                        let count = cell.count
                        widths[column] = max(widths[column], count)
                        length += count + 3
                    }
                    length += 1
                }
                lengths.append(length)
                blocks.append(.table(header: header.map(inline), rows: rows.map { $0.map(inline) }, widths: widths))
            }
        }
        let result = Prepared(blocks, lengths: lengths)
        cache.setObject(result, forKey: key, cost: raw.utf8.count)
        return result
    }

    static func tablePreview(_ raw: String) -> Prepared? {
        guard raw.contains("|") else { return nil }
        let result = prepared(raw)
        return result.hasTable ? result : nil
    }

    /// Replies read as prose, in a serif.
    static let prose = Font.system(.body, design: .serif)

    /// Inline Markdown (with file links), fenced code blocks kept as they are: read
    /// inline-only, a block became one squashed line with its language ("rust") in it.
    static func inline(_ s: String) -> AttributedString {
        guard s.contains("```") else { return inlineProse(s) }
        var out = AttributedString()
        for (i, part) in fenceParts(s).enumerated() {
            if i > 0 { out += AttributedString("\n") }
            switch part {
            case .prose(let p): out += inlineProse(p)
            case .code(let c):
                var code = AttributedString(c)
                code.font = Theme.mono
                out += code
            }
        }
        return out
    }

    private static func terminalProse(_ text: String) -> String {
        text.components(separatedBy: "\n").map { line in
            let trimmed = line.trimmingCharacters(in: .whitespaces)
            let hashes = trimmed.prefix { $0 == "#" }
            if (1...6).contains(hashes.count), trimmed.dropFirst(hashes.count).hasPrefix(" ") {
                return "**" + trimmed.dropFirst(hashes.count + 1) + "**"
            }
            if trimmed.hasPrefix("* ") || trimmed.hasPrefix("+ ") {
                return String(line.prefix { $0.isWhitespace }) + "- " + trimmed.dropFirst(2)
            }
            return line
        }.joined(separator: "\n")
    }

    private static func inlineProse(_ s: String) -> AttributedString {
        FileMention.linked((try? AttributedString(markdown: s, options: .init(interpretedSyntax: .inlineOnlyPreservingWhitespace)))
            ?? AttributedString(s))
    }

    enum FencePart: Equatable { case prose(String), code(String) }

    /// `text` split at ``` fences; an unclosed fence (still being written) runs to the end.
    static func fenceParts(_ text: String) -> [FencePart] {
        var parts: [FencePart] = []
        var buf: [Substring] = []
        var inCode = false
        func flush() {
            let joined = buf.joined(separator: "\n")
            if inCode { parts.append(.code(joined)) } else if !joined.isEmpty { parts.append(.prose(joined)) }
            buf = []
        }
        for line in text.split(separator: "\n", omittingEmptySubsequences: false) {
            if line.trimmingCharacters(in: .whitespaces).hasPrefix("```") {
                flush()
                inCode.toggle()
            } else {
                buf.append(line)
            }
        }
        flush()
        return parts
    }
}

/// A file a reply names (`VILMAS_SKRIVBOK.pdf`, `out/umap.png`, `report.docx`): a link that
/// opens it from the Mac (`styrman-file:` URLs, handled by the session's screen).
enum FileMention {
    static let scheme = "styrman-file"

    /// A file name or path ending in a kind the phone can open (the Mac serves the
    /// same kinds, see styrd's `mime_of`); not part of a web address.
    private nonisolated(unsafe) static let pattern = #/(?i)(?:^|[^\w/.:~-])((?:~/|\.{0,2}/)?\w[\w./~-]*\.(?:pdf|png|jpe?g|gif|webp|heic|svg|tiff?|txt|log|md|markdown|csv|tsv|json|html?|rtf|docx?|xlsx?|pptx?|key|pages|numbers|epub|mp4|mov|mp3|m4a|wav))(?![\w/-])/#

    static func url(path: String) -> URL? {
        var c = URLComponents()
        c.scheme = scheme
        c.host = "open"
        c.queryItems = [URLQueryItem(name: "path", value: path)]
        return c.url
    }

    static func path(of url: URL) -> String? {
        guard url.scheme == scheme else { return nil }
        return URLComponents(url: url, resolvingAgainstBaseURL: false)?
            .queryItems?.first { $0.name == "path" }?.value
    }

    /// The paths `text` names, in order.
    static func paths(in text: String) -> [String] {
        // A `code span` that is a path is taken whole, spaces and all
        // (`~/Downloads/An AI-native HAGA.pdf`, not "HAGA.pdf").
        let spans = text.matches(of: codeSpan)
        let inSpan = { (i: String.Index) in spans.contains { $0.range.contains(i) } }
        var found: [(String.Index, String)] = spans.map { ($0.range.lowerBound, String($0.output.1)) }
        for m in text.matches(of: pattern) where !inSpan(m.output.1.startIndex) {
            found.append((m.output.1.startIndex, String(m.output.1)))
        }
        return found.sorted { $0.0 < $1.0 }.map(\.1)
    }

    /// A path in backticks that holds a space: one file, not its last word.
    private nonisolated(unsafe) static let codeSpan = #/`((?:~/|\.{0,2}/)?[^`\n]* [^`\n]*\.(?i:pdf|png|jpe?g|gif|webp|heic|svg|tiff?|txt|log|md|markdown|csv|tsv|json|html?|rtf|docx?|xlsx?|pptx?|key|pages|numbers|epub|mp4|mov|mp3|m4a|wav))`/#

    /// Whether `text` (a whole inline-code run) is a path with spaces.
    static func spacedPath(_ text: String) -> Bool {
        text.contains(" ") && ("`" + text + "`").wholeMatch(of: codeSpan) != nil
    }

    /// `a` with each file it names made a link (leaving links it already has).
    static func linked(_ a: AttributedString) -> AttributedString {
        var out = a
        let plain = String(a.characters)
        guard plain.contains(".") else { return out }
        // Inline code that is a path with spaces: link it whole.
        var whole: [Range<AttributedString.Index>] = []
        for run in a.runs where run.inlinePresentationIntent?.contains(.code) == true && run.link == nil {
            let text = String(a[run.range].characters)
            if spacedPath(text), let url = url(path: text) {
                out[run.range].link = url
                whole.append(run.range)
            }
        }
        for m in plain.matches(of: pattern) {
            let r = m.output.1.startIndex..<m.output.1.endIndex
            let start = plain.distance(from: plain.startIndex, to: r.lowerBound)
            let length = plain.distance(from: r.lowerBound, to: r.upperBound)
            let lo = out.characters.index(out.startIndex, offsetBy: start)
            let hi = out.characters.index(lo, offsetBy: length)
            guard !whole.contains(where: { $0.contains(lo) }),
                  out[lo..<hi].runs.allSatisfy({ $0.link == nil }),
                  let url = url(path: String(plain[r])) else { continue }
            out[lo..<hi].link = url
        }
        return out
    }
}

/// A Markdown table: header in bold, lines between rows, wide ones scroll sideways.
struct TableBlock: View {
    @Environment(\.terminalLook) private var terminal
    @Environment(\.terminalFont) private var terminalFont
    let header: [AttributedString]
    let rows: [[AttributedString]]
    let widths: [Int]

    var body: some View {
        // Scroll sideways only when it doesn't fit.
        ViewThatFits(in: .horizontal) {
            grid
            ScrollView(.horizontal, showsIndicators: false) { grid }
        }
        .font(terminal ? terminalFont : .subheadline)
        .background(terminal ? AnyShapeStyle(Color.clear) : AnyShapeStyle(.quaternary.opacity(0.5)), in: RoundedRectangle(cornerRadius: terminal ? 0 : 10))
    }

    private var grid: some View {
            Grid(alignment: .topLeading, horizontalSpacing: 14, verticalSpacing: 7) {
                GridRow {
                    ForEach(Array(header.enumerated()), id: \.offset) { k, h in
                        cell(h, column: k).fontWeight(.semibold)
                    }
                }
                ForEach(Array(rows.enumerated()), id: \.offset) { _, row in
                    Divider().gridCellUnsizedAxes(.horizontal)
                    GridRow {
                        ForEach(Array(row.enumerated()), id: \.offset) { k, c in cell(c, column: k) }
                    }
                }
            }
            .padding(12)
    }

    /// Short columns take their own width; long ones wrap at a readable width.
    @ViewBuilder private func cell(_ text: AttributedString, column: Int) -> some View {
        Group {
            if widths[column] <= 24 {
                Text(text).fixedSize()
            } else {
                // A set width lets long cells wrap while keeping the table readable.
                Text(text).fixedSize(horizontal: false, vertical: true)
                    .frame(width: header.count <= 2 ? 210 : 150, alignment: .leading)
            }
        }
        #if targetEnvironment(macCatalyst) || os(macOS)
        .textSelection(.enabled)
        #endif
    }

}

#if canImport(UIKit)
/// Text in the conversation that selects like text anywhere on iOS: long-press a
/// word, drag the handles, then Copy, Look Up or Share. A UITextView sized to its
/// text (SwiftUI's Text only copies all of it).
struct InlineSelectableText: UIViewRepresentable {
    let text: AttributedString
    var replyFont: ReplyFont = .defaultValue
    var quoteReply: (() -> Void)? = nil
    var quoteSelection: ((String) -> Void)? = nil

    @Environment(\.dynamicTypeSize) private var dynamicTypeSize

    func makeCoordinator() -> LinkTaps { LinkTaps() }

    func makeUIView(context: Context) -> UITextView {
        let v = UITextView()
        v.delegate = context.coordinator
        context.coordinator.open = context.environment.openURL
        context.coordinator.quoteReply = quoteReply
        context.coordinator.quoteSelection = quoteSelection
        v.isEditable = false
        v.isSelectable = true
        v.isScrollEnabled = false
        v.backgroundColor = .clear
        v.textContainerInset = .zero
        v.textContainer.lineFragmentPadding = 0
        v.adjustsFontForContentSizeCategory = true
        v.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
        updateText(v, coordinator: context.coordinator)
        return v
    }

    func updateUIView(_ v: UITextView, context: Context) {
        context.coordinator.open = context.environment.openURL
        context.coordinator.quoteReply = quoteReply
        context.coordinator.quoteSelection = quoteSelection
        updateText(v, coordinator: context.coordinator)
    }

    private func updateText(_ view: UITextView, coordinator: LinkTaps) {
        guard coordinator.text != text
                || coordinator.dynamicTypeSize != dynamicTypeSize
                || coordinator.replyFont != replyFont else { return }
        coordinator.text = text
        coordinator.dynamicTypeSize = dynamicTypeSize
        coordinator.replyFont = replyFont
        coordinator.measuredSize = nil
        view.attributedText = SelectableText.render(text, replyFont: replyFont)
    }

    func sizeThatFits(_ proposal: ProposedViewSize, uiView v: UITextView, context: Context) -> CGSize? {
        let width = proposal.width ?? UIScreen.main.bounds.width - 32
        if let size = context.coordinator.measuredSize, size.width == width { return size }
        let fit = v.sizeThatFits(CGSize(width: width, height: .greatestFiniteMagnitude))
        let size = CGSize(width: width, height: ceil(fit.height))
        context.coordinator.measuredSize = size
        return size
    }
}

/// A link tapped in a UITextView goes where a SwiftUI link would: the screen's
/// `openURL` (file mentions open from the Mac; web links in the browser).
final class LinkTaps: NSObject, UITextViewDelegate {
    var open: OpenURLAction?
    var text: AttributedString?
    var dynamicTypeSize: DynamicTypeSize?
    var replyFont: ReplyFont?
    var measuredSize: CGSize?
    var quoteReply: (() -> Void)?
    var quoteSelection: ((String) -> Void)?

    func textView(_ textView: UITextView, editMenuForTextInRanges ranges: [NSValue],
                  suggestedActions: [UIMenuElement]) -> UIMenu? {
        guard let quoteReply, let quoteSelection else { return nil }
        var actions: [UIMenuElement] = [
            UIAction(title: "Quote", image: UIImage(systemName: "quote.opening")) { _ in quoteReply() }
        ]
        if let excerpt = QuoteReply.selection(in: textView.text ?? "", ranges: ranges.map(\.rangeValue)) {
            actions.append(UIAction(title: "Quote Selection") { _ in quoteSelection(excerpt) })
        }
        return UIMenu(children: actions + suggestedActions)
    }

    func textView(_ textView: UITextView, primaryActionFor textItem: UITextItem,
                  defaultAction: UIAction) -> UIAction? {
        guard case .link(let url) = textItem.content, let open else { return defaultAction }
        return UIAction { _ in open(url) }
    }
}
#endif

struct QuotePreview: View {
    let excerpt: String
    let remove: () -> Void

    var body: some View {
        HStack(alignment: .top, spacing: 8) {
            Image(systemName: "quote.opening").accessibilityHidden(true)
            ViewThatFits(in: .vertical) {
                excerptText
                ScrollView { excerptText }
            }
            .frame(maxHeight: 100)
            Button(action: remove) {
                Image(systemName: "xmark.circle.fill")
            }
            .buttonStyle(.plain)
            .accessibilityLabel("Remove quote")
        }
        .font(.callout)
        .padding(8)
        .background(.quaternary.opacity(0.5), in: RoundedRectangle(cornerRadius: Theme.Radius.control))
    }

    private var excerptText: some View {
        Text(verbatim: excerpt)
            .fixedSize(horizontal: false, vertical: true)
            .frame(maxWidth: .infinity, alignment: .leading)
            .textSelection(.enabled)
    }
}

#if targetEnvironment(macCatalyst) || os(macOS)
private struct ReplyQuoteMenu<Content: View>: View {
    let content: Content
    let text: () -> String
    let onQuote: (String) -> Void
    @State private var choosingQuote = false

    var body: some View {
        content
            .contextMenu {
                Button("Quote", systemImage: "quote.opening") { onQuote(text()) }
                Button("Quote Selection…") { choosingQuote = true }
            }
            .sheet(isPresented: $choosingQuote) {
                ReplyQuoteSelection(text: text(), onQuote: onQuote)
            }
    }
}

/// SwiftUI's selectable Text owns its selection. Open a single native text view
/// on demand so the conversation can keep its existing renderer and row costs.
private struct ReplyQuoteSelection: View {
    let text: String
    let onQuote: (String) -> Void
    @Environment(\.dismiss) private var dismiss
    @State private var selection: String?

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            Text("Select text to quote").font(.headline)
            QuoteSelectionText(text: text) { selection = $0 }
            HStack {
                Spacer()
                Button("Cancel") { dismiss() }
                    .keyboardShortcut(.cancelAction)
                Button("Quote Selection") {
                    guard let selection else { return }
                    onQuote(selection)
                    dismiss()
                }
                .buttonStyle(.borderedProminent)
                .disabled(selection == nil)
            }
        }
        .padding(16)
        #if os(macOS)
        .frame(minWidth: 480, idealWidth: 600, minHeight: 240, idealHeight: 400)
        #endif
    }
}

#if os(macOS)
private struct QuoteSelectionText: NSViewRepresentable {
    let text: String
    let onSelection: (String?) -> Void

    func makeNSView(context: Context) -> NSScrollView {
        let scroll = NSTextView.scrollableTextView()
        guard let view = scroll.documentView as? NSTextView else { return scroll }
        view.string = text
        view.font = .systemFont(ofSize: NSFont.systemFontSize)
        view.isEditable = false
        view.textContainerInset = NSSize(width: 4, height: 6)
        view.delegate = context.coordinator
        return scroll
    }

    func updateNSView(_ scroll: NSScrollView, context: Context) {
        context.coordinator.onSelection = onSelection
    }

    func makeCoordinator() -> Coordinator { Coordinator(onSelection: onSelection) }

    final class Coordinator: NSObject, NSTextViewDelegate {
        var onSelection: (String?) -> Void

        init(onSelection: @escaping (String?) -> Void) { self.onSelection = onSelection }

        func textViewDidChangeSelection(_ notification: Notification) {
            guard let view = notification.object as? NSTextView else { return }
            onSelection(QuoteReply.selection(in: view.string, ranges: view.selectedRanges.map(\.rangeValue)))
        }
    }
}
#else
private struct QuoteSelectionText: UIViewRepresentable {
    let text: String
    let onSelection: (String?) -> Void

    func makeUIView(context: Context) -> UITextView {
        let view = UITextView()
        view.text = text
        view.font = .preferredFont(forTextStyle: .body)
        view.adjustsFontForContentSizeCategory = true
        view.isEditable = false
        view.delegate = context.coordinator
        return view
    }

    func updateUIView(_ view: UITextView, context: Context) {
        context.coordinator.onSelection = onSelection
    }

    func makeCoordinator() -> Coordinator { Coordinator(onSelection: onSelection) }

    final class Coordinator: NSObject, UITextViewDelegate {
        var onSelection: (String?) -> Void

        init(onSelection: @escaping (String?) -> Void) { self.onSelection = onSelection }

        func textViewDidChangeSelection(_ view: UITextView) {
            onSelection(QuoteReply.selection(in: view.text ?? "", ranges: [view.selectedRange]))
        }
    }
}
#endif
#endif


extension EnvironmentValues {
    /// The session whose terminal "Run in terminal" on a code block uses.
    @Entry var codeRunSession: String? = nil
}

/// Tap (or right-click) a code block: Copy, or Run in terminal (typed, not run).
private struct CodeActions: ViewModifier {
    let code: String
    @Binding var choice: String?
    let canRun: Bool
    let run: (String) -> Void

    func body(content: Content) -> some View {
        content
            .contentShape(Rectangle())
            .onTapGesture { choice = code }
            .contextMenu { buttons(code) }
            .confirmationDialog("Code", isPresented: Binding(
                get: { choice == code },
                set: { if !$0, choice == code { choice = nil } }
            ), titleVisibility: .hidden) {
                buttons(code)
            }
            .accessibilityAction(named: "Copy code") { copy(code) }
    }

    @ViewBuilder private func buttons(_ code: String) -> some View {
        Button("Copy", systemImage: "doc.on.doc") { copy(code) }
        if canRun {
            Button("Run in terminal", systemImage: "terminal") { run(code) }
        }
    }

    private func copy(_ code: String) {
        #if os(macOS)
        NSPasteboard.general.clearContents()
        NSPasteboard.general.setString(code, forType: .string)
        #else
        UIPasteboard.general.string = code
        #endif
    }
}
