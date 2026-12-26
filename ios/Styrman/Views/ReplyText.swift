// A reply's text with its tables drawn as tables (inline Markdown has none).

import SwiftUI
#if os(macOS)
import AppKit
#endif

struct ReplyText: View {
    private let raw: String
    private let selectable: Bool
    private let onQuote: ((String) -> Void)?
    private let sessionReply: Bool
    @Environment(\.terminalLook) private var terminal
    @Environment(\.terminalFont) private var terminalFont
    /// Set by a session's conversation: code blocks offer "Run in terminal" there.
    @Environment(\.codeRunSession) private var codeRunSession
    @Environment(\.replyCaptureContext) private var captureContext
    @Environment(\.terminalTextSize) private var terminalTextSize
    @Environment(DaemonConnection.self) private var connection: DaemonConnection?
    private let ownPrompt: Bool
    private let codeAgentTint: Color?
    @State private var codeChoice: String?
    @AppStorage(ReplyFont.key) private var replyFont = ReplyFont.defaultValue

    init(raw: String, selectable: Bool = false, sessionReply: Bool = false, ownPrompt: Bool = false,
         codeAgentTint: Color? = nil,
         onQuote: ((String) -> Void)? = nil) {
        self.raw = raw
        self.selectable = selectable
        self.onQuote = onQuote
        self.sessionReply = sessionReply
        self.ownPrompt = ownPrompt
        self.codeAgentTint = codeAgentTint
    }

    var body: some View {
        let prepared = Self.prepared(raw, terminal: terminal, inlineCommands: sessionReply)
        let blocks = prepared.blocks
        let capture = capture
        #if targetEnvironment(macCatalyst) || os(macOS)
        if onQuote != nil || capture != nil {
            ReplyQuoteMenu(content: replyBlocks(blocks), text: { prepared.plainText }, onQuote: onQuote, capture: capture)
        } else {
            replyBlocks(blocks)
        }
        #else
        replyBlocks(blocks, quoteReply: onQuote.map { quote in
            { quote(prepared.plainText) }
        }, captureText: capture.map { capture in
            { action, selection in capture.save(action, text: selection ?? prepared.plainText) }
        })
        #endif
    }

    static func quoteText(_ raw: String, terminal: Bool) -> String {
        prepared(raw, terminal: terminal).plainText
    }

    private var capture: ReplyCapture? {
        guard sessionReply, let captureContext, let connection, !connection.isDemo else { return nil }
        return ReplyCapture(context: captureContext, connection: connection)
    }

    @ViewBuilder private func replyBlocks(_ blocks: [Block], quoteReply: (() -> Void)? = nil,
                             captureText: ((ReplyCaptureAction, String?) -> Void)? = nil) -> some View {
        let theme = Theme.selected
        let textColor = ownPrompt && theme.isCode ? Theme.ownMessage : Theme.textPrimary
        let proseTint = theme.isCode && !ownPrompt ? codeAgentTint : nil
        let content = VStack(alignment: .leading, spacing: terminal ? 3 : 10) {
            ForEach(Array(blocks.enumerated()), id: \.offset) { _, block in
                switch block {
                #if os(iOS) && !targetEnvironment(macCatalyst)
                case .text(let text) where terminal && selectable && captureText != nil:
                    InlineSelectableText(text: text, replyFont: replyFont, terminalSize: terminalTextSize,
                                         theme: theme, ownPrompt: ownPrompt, codeAgentTint: proseTint,
                                         quoteReply: quoteReply, quoteSelection: onQuote, captureText: captureText)
                #endif
                case .text(let text) where terminal:
                    Text(Self.tintedProse(text, base: textColor, tint: proseTint)).font(terminalFont).lineSpacing(0)
                        .foregroundStyle(textColor)
                        .textSelection(.enabled)
                        .frame(maxWidth: .infinity, alignment: .leading)
                case .text(let text) where selectable:
                    #if targetEnvironment(macCatalyst) || os(macOS)
                    // The Mac: SwiftUI's text selects ranges there, and a UIKit text
                    // view per reply made opening a session stall (~0.3 s for 30).
                    Text(Self.tintedProse(text, base: textColor, tint: proseTint)).font(replyFont.font).lineSpacing(3)
                        .foregroundStyle(textColor)
                        .textSelection(.enabled)
                        .frame(maxWidth: .infinity, alignment: .leading)
                    #else
                    InlineSelectableText(text: text, replyFont: replyFont, theme: theme, ownPrompt: ownPrompt,
                                         codeAgentTint: proseTint,
                                         quoteReply: quoteReply, quoteSelection: onQuote, captureText: captureText)
                    #endif
                case .text(let text):
                    #if targetEnvironment(macCatalyst) || os(macOS)
                    Text(Self.tintedProse(text, base: textColor, tint: proseTint)).font(replyFont.font).lineSpacing(3)
                        .foregroundStyle(textColor)
                        .textSelection(.enabled)
                        .frame(maxWidth: .infinity, alignment: .leading)
                    #else
                    Text(Self.tintedProse(text, base: textColor, tint: proseTint)).font(replyFont.font).lineSpacing(3)
                        .foregroundStyle(textColor)
                        .frame(maxWidth: .infinity, alignment: .leading)
                    #endif
                case .code(let code) where terminal:
                    Text(code).font(terminalFont).lineSpacing(0)
                        .foregroundStyle(textColor)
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
                            .foregroundStyle(textColor)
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
                        .contextMenu {
                            Button("Copy as table", systemImage: "doc.on.doc") {
                                ReplyClipboard.copy(ReplyTableFormat.tsv.serialize(header: header, rows: rows))
                            }
                            Button("Copy as CSV", systemImage: "doc.on.doc") {
                                ReplyClipboard.copy(ReplyTableFormat.csv.serialize(header: header, rows: rows))
                            }
                        }
                }
            }
        }
        if ownPrompt && theme.isCode {
            HStack(alignment: .firstTextBaseline, spacing: 0) {
                Text(theme.promptPrefix).font(Theme.mono).foregroundStyle(textColor)
                content
            }
        } else {
            content
        }
    }

    private static func tintedProse(_ text: AttributedString, base: Color, tint: Color?) -> AttributedString {
        guard let tint else { return text }
        let color = Theme.agentHint(base, tint, by: Theme.codeProseTint)
        var result = text
        for run in text.runs where run.link == nil && run.foregroundColor == nil
            && run.inlinePresentationIntent?.contains(.code) != true {
            result[run.range].foregroundColor = color
        }
        return result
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

    private enum Block {
        case text(AttributedString)
        case code(String)
        case table(header: [AttributedString], rows: [[AttributedString]], widths: [Int])
    }

    private final class Prepared {
        let blocks: [Block]

        init(_ blocks: [Block]) { self.blocks = blocks }

        var plainText: String {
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
    }

    // Keep parsed messages available when scrolling back, with a bound on retained text.
    private static let cache: NSCache<NSString, Prepared> = {
        let cache = NSCache<NSString, Prepared>()
        cache.countLimit = 256
        cache.totalCostLimit = 2 * 1024 * 1024
        return cache
    }()

    private static func prepared(_ raw: String, terminal: Bool = false, inlineCommands: Bool = false) -> Prepared {
        let key = ("\(terminal):\(inlineCommands):" + raw) as NSString
        if let cached = cache.object(forKey: key) { return cached }
        let parsed = ReplyMarkdown.blocks(raw)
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
                            let formatted = inlineProse(terminal ? terminalProse(trimmed) : trimmed, commands: inlineCommands)
                            blocks.append(.text(formatted))
                        case .code(let c):
                            blocks.append(.code(c))
                        }
                    }
                } else {
                    let formatted = inlineProse(terminal ? terminalProse(text) : text, commands: inlineCommands)
                    blocks.append(.text(formatted))
                }
            case .table(let header, let rows):
                var widths = header.map(\.count)
                for row in rows {
                    for (column, cell) in row.enumerated() {
                        let count = cell.count
                        widths[column] = max(widths[column], count)
                    }
                }
                func formatCell(_ cell: String) -> AttributedString {
                    let parsed = inline(cell)
                    #if os(iOS)
                    if inlineCommands { return WebPreviewURL.linked(parsed) }
                    #endif
                    return parsed
                }
                blocks.append(.table(header: header.map(formatCell), rows: rows.map { $0.map(formatCell) }, widths: widths))
            }
        }
        let result = Prepared(blocks)
        cache.setObject(result, forKey: key, cost: raw.utf8.count)
        return result
    }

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

    static func inlineProse(_ s: String, commands: Bool = false) -> AttributedString {
        let linkCommands = commands && s.contains("`")
        let options = AttributedString.MarkdownParsingOptions(
            interpretedSyntax: .inlineOnlyPreservingWhitespace, appliesSourcePositionAttributes: linkCommands
        )
        let parsed = LuntaLink.restricted((try? AttributedString(markdown: s, options: options)) ?? AttributedString(s))
        let withCommands = LuntaLink.linked(linkCommands ? InlineCommand.linked(parsed, source: s) : parsed)
        #if os(iOS)
        if commands { return FileMention.linked(WebPreviewURL.linked(withCommands)) }
        #endif
        return FileMention.linked(withCommands)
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

enum InlineCommand {
    private static let scheme = "styrman-code"
    private static let commandWords: Set<String> = [
        "brew", "bun", "cargo", "cat", "cd", "chmod", "clear", "cmake", "cp", "curl",
        "dart", "df", "docker", "du", "echo", "exit", "find", "flutter", "gh", "git",
        "go", "grep", "head", "java", "jq", "kubectl", "ls", "make", "man", "mkdir",
        "mv", "node", "npm", "npx", "open", "pip", "pip3", "pnpm", "pwd", "python",
        "python3", "rg", "rm", "rsync", "ruby", "sh", "ssh", "sudo", "swift", "tail",
        "tar", "which", "whoami", "xcodebuild", "yarn", "zsh"
    ]

    static func looksLikeCommand(_ text: String) -> Bool {
        guard !text.contains(where: \.isNewline),
              !text.unicodeScalars.contains(where: { ($0.value < 32 && $0.value != 9) || $0.value == 127 }) else {
            return false
        }
        let trimmed = text.trimmingCharacters(in: .whitespaces)
        let words = trimmed.split(maxSplits: 1, whereSeparator: \.isWhitespace)
        guard let first = words.first else { return false }
        if commandWords.contains(String(first)) { return true }
        return words.count > 1 && !FileMention.spacedPath(trimmed)
            && !first.contains("://") && !first.hasPrefix("/") && !first.hasPrefix("~/")
    }

    static func linked(_ text: AttributedString, source: String) -> AttributedString {
        var result = text
        for run in text.runs where run.inlinePresentationIntent?.contains(.code) == true && run.link == nil {
            let code = String(text[run.range].characters)
            // Markdown flattens multiline code spans to one line for display.
            guard looksLikeCommand(code), let position = run.markdownSourcePosition,
                  let range = Range(position, in: source),
                  !source[range].contains(where: \.isNewline) else { continue }
            var url = URLComponents()
            url.scheme = scheme
            url.host = "actions"
            url.queryItems = [URLQueryItem(name: "text", value: code)]
            result[run.range].link = url.url
        }
        result.markdownSourcePosition = nil
        return result
    }

    static func text(for url: URL) -> String? {
        guard url.scheme == scheme, url.host == "actions",
              let code = URLComponents(url: url, resolvingAgainstBaseURL: false)?
                .queryItems?.first(where: { $0.name == "text" })?.value,
              looksLikeCommand(code) else { return nil }
        return code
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

enum ReplyTableFormat {
    case tsv, csv

    /// Markdown attributes are discarded here. Quote cells that contain a delimiter,
    /// quote or line break so spreadsheet imports keep the cell boundaries.
    func serialize(header: [AttributedString], rows: [[AttributedString]]) -> String {
        let separator = self == .csv ? "," : "\t"
        return ([header] + rows).map { row in
            row.map { cell in
                let plain = String(cell.characters)
                let first = plain.first { !$0.isWhitespace }
                let safe = first.map { "=+-@".contains($0) } == true ? "'" + plain : plain
                if safe.contains(separator) || safe.contains("\"") || safe.contains(where: \.isNewline) {
                    return "\"" + safe.replacingOccurrences(of: "\"", with: "\"\"") + "\""
                }
                return safe
            }.joined(separator: separator)
        }.joined(separator: self == .csv ? "\r\n" : "\n")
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
    var terminalSize: TerminalLook.Size? = nil
    var theme: AppTheme = .defaultValue
    var ownPrompt = false
    var codeAgentTint: Color? = nil
    var quoteReply: (() -> Void)? = nil
    var quoteSelection: ((String) -> Void)? = nil
    var captureText: ((ReplyCaptureAction, String?) -> Void)? = nil

    @Environment(\.dynamicTypeSize) private var dynamicTypeSize

    func makeCoordinator() -> LinkTaps { LinkTaps() }

    func makeUIView(context: Context) -> UITextView {
        let v = UITextView()
        v.delegate = context.coordinator
        context.coordinator.open = context.environment.openURL
        context.coordinator.quoteReply = quoteReply
        context.coordinator.quoteSelection = quoteSelection
        context.coordinator.captureText = captureText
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
        context.coordinator.captureText = captureText
        updateText(v, coordinator: context.coordinator)
    }

    private func updateText(_ view: UITextView, coordinator: LinkTaps) {
        guard coordinator.text != text
                || coordinator.dynamicTypeSize != dynamicTypeSize
                || coordinator.replyFont != replyFont
                || coordinator.terminalSize != terminalSize
                || coordinator.theme != theme
                || coordinator.ownPrompt != ownPrompt
                || coordinator.codeAgentTint != codeAgentTint else { return }
        coordinator.text = text
        coordinator.dynamicTypeSize = dynamicTypeSize
        coordinator.replyFont = replyFont
        coordinator.terminalSize = terminalSize
        coordinator.measuredSize = nil
        coordinator.theme = theme
        coordinator.ownPrompt = ownPrompt
        coordinator.codeAgentTint = codeAgentTint
        view.attributedText = SelectableText.render(text, replyFont: replyFont, terminalSize: terminalSize,
                                                    theme: theme, ownPrompt: ownPrompt,
                                                    codeAgentTint: codeAgentTint, typeSize: dynamicTypeSize)
        view.tintColor = theme.isCode ? UIColor(Theme.Palette.accent.color(in: theme)) : nil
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
    var terminalSize: TerminalLook.Size?
    var theme: AppTheme?
    var ownPrompt = false
    var codeAgentTint: Color?
    var measuredSize: CGSize?
    var quoteReply: (() -> Void)?
    var quoteSelection: ((String) -> Void)?
    var captureText: ((ReplyCaptureAction, String?) -> Void)?

    func textView(_ textView: UITextView, editMenuForTextInRanges ranges: [NSValue],
                  suggestedActions: [UIMenuElement]) -> UIMenu? {
        guard quoteReply != nil || captureText != nil else { return nil }
        let selection = QuoteReply.selection(in: textView.text ?? "", ranges: ranges.map(\.rangeValue))
        var actions: [UIMenuElement] = []
        if let quoteReply {
            actions.append(UIAction(title: "Quote", image: UIImage(systemName: "quote.opening")) { _ in quoteReply() })
        }
        if let selection, let quoteSelection {
            actions.append(UIAction(title: "Quote Selection") { _ in quoteSelection(selection) })
        }
        if let captureText {
            actions += ReplyCaptureAction.allCases.map { action in
                UIAction(title: action.title, image: UIImage(systemName: action.symbol)) { _ in
                    captureText(action, selection)
                }
            }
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

struct ReplyCaptureContext: Equatable {
    let session: String
    let folder: String
    let machine: String?
}

enum ReplyCaptureAction: CaseIterable {
    case idea, note, task

    var title: String {
        switch self {
        case .idea: "Save to Ideas"
        case .note: "Add to Notes"
        case .task: "Add as task"
        }
    }

    var symbol: String {
        switch self {
        case .idea: "lightbulb"
        case .note: "note.text"
        case .task: "checklist"
        }
    }
}

@MainActor
private struct ReplyCapture {
    let context: ReplyCaptureContext
    let connection: DaemonConnection

    func save(_ action: ReplyCaptureAction, text: String) {
        let text = text.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !text.isEmpty else { return }
        let message: String
        switch action {
        case .idea:
            IdeasStore.shared.add(text, folder: context.folder, machine: context.machine)
            message = "Saved to Ideas"
        case .note:
            connection.addNote(scope: context.folder, text: text)
            guard connection.state == .connected else { return }
            message = connection.canDecideNotes ? "Sent to Notes" : "Note suggested"
        case .task:
            connection.addTask(folder: context.folder, text: text)
            guard connection.state == .connected else { return }
            message = "Task sent"
        }
        let feedback = DaemonConnection.ReplyCaptureFeedback(session: context.session, message: message)
        connection.replyCaptureFeedback = feedback
        Task { [weak connection] in
            try? await Task.sleep(for: .seconds(1.5))
            if connection?.replyCaptureFeedback == feedback { connection?.replyCaptureFeedback = nil }
        }
    }

    @ViewBuilder func buttons(text: @escaping () -> String, onSave: (() -> Void)? = nil) -> some View {
        ForEach(ReplyCaptureAction.allCases, id: \.self) { action in
            Button(action.title, systemImage: action.symbol) {
                save(action, text: text())
                onSave?()
            }
        }
    }
}

#if targetEnvironment(macCatalyst) || os(macOS)
private struct ReplyQuoteMenu<Content: View>: View {
    let content: Content
    let text: () -> String
    let onQuote: ((String) -> Void)?
    let capture: ReplyCapture?
    /// What this reply is drawn at, carried into the sheet (not inherited).
    @Environment(\.textSizing) private var textSizing
    @Environment(\.terminalLook) private var terminal
    @Environment(\.terminalTextSize) private var terminalSize
    @Environment(\.dynamicTypeSize) private var typeSize
    @State private var choosingQuote = false

    var body: some View {
        content
            .contextMenu {
                if let onQuote {
                    Button("Quote", systemImage: "quote.opening") { onQuote(text()) }
                    Button("Quote Selection…") { choosingQuote = true }
                } else if capture != nil {
                    Button("Select Text…") { choosingQuote = true }
                }
                if let capture { capture.buttons(text: text) }
            }
            .sheet(isPresented: $choosingQuote) {
                ReplyQuoteSelection(text: text(), onQuote: onQuote, capture: capture,
                                    terminalSize: terminal ? terminalSize : nil, typeSize: typeSize)
                    .carryingTextSize(textSizing)
            }
    }
}

/// SwiftUI's selectable Text owns its selection. Open a single native text view
/// on demand so the conversation can keep its existing renderer and row costs.
private struct ReplyQuoteSelection: View {
    let text: String
    let onQuote: ((String) -> Void)?
    let capture: ReplyCapture?
    /// The conversation size when the reply is drawn as a terminal; the body size otherwise.
    var terminalSize: TerminalLook.Size? = nil
    var typeSize: DynamicTypeSize = .large
    @Environment(\.dismiss) private var dismiss
    @State private var selection: String?

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            Text(onQuote == nil ? "Select text to save" : "Select text to quote").font(.headline)
            QuoteSelectionText(text: text, terminalSize: terminalSize, typeSize: typeSize) { selection = $0 }
            HStack {
                Spacer()
                Button("Cancel") { dismiss() }
                    .keyboardShortcut(.cancelAction)
                if let capture {
                    Menu("Save Selection") {
                        if let selection { capture.buttons(text: { selection }, onSave: { dismiss() }) }
                    }
                    .disabled(selection == nil)
                }
                if let onQuote {
                    Button("Quote Selection") {
                        guard let selection else { return }
                        onQuote(selection)
                        dismiss()
                    }
                    .buttonStyle(.borderedProminent)
                    .disabled(selection == nil)
                }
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
    let terminalSize: TerminalLook.Size?
    let typeSize: DynamicTypeSize
    let onSelection: (String?) -> Void

    func makeNSView(context: Context) -> NSScrollView {
        let scroll = NSTextView.scrollableTextView()
        guard let view = scroll.documentView as? NSTextView else { return scroll }
        view.string = text
        view.font = font
        view.isEditable = false
        view.textContainerInset = NSSize(width: 4, height: 6)
        view.delegate = context.coordinator
        return scroll
    }

    private var font: NSFont {
        terminalSize?.nsFont(typeSize: typeSize) ?? .systemFont(ofSize: NSFont.systemFontSize * typeSize.macScale)
    }

    func updateNSView(_ scroll: NSScrollView, context: Context) {
        context.coordinator.onSelection = onSelection
        if let view = scroll.documentView as? NSTextView, view.font != font { view.font = font }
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
    let terminalSize: TerminalLook.Size?
    let typeSize: DynamicTypeSize
    let onSelection: (String?) -> Void

    func makeUIView(context: Context) -> UITextView {
        let view = UITextView()
        view.text = text
        view.font = font
        view.isEditable = false
        view.delegate = context.coordinator
        return view
    }

    private var font: UIFont {
        if let terminalSize { return terminalSize.uiFont(typeSize: typeSize) }
        return .preferredFont(forTextStyle: .body,
                              compatibleWith: UITraitCollection(preferredContentSizeCategory: UIContentSizeCategory(typeSize)))
    }

    func updateUIView(_ view: UITextView, context: Context) {
        context.coordinator.onSelection = onSelection
        if view.font != font { view.font = font }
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
    @Entry var codeAgentTint: Color? = nil
    @Entry var replyCaptureContext: ReplyCaptureContext? = nil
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
            .contextMenu { CodeActionButtons(code: code, canRun: canRun, run: run) }
            .confirmationDialog("Code", isPresented: Binding(
                get: { choice == code },
                set: { if !$0, choice == code { choice = nil } }
            ), titleVisibility: .hidden) {
                CodeActionButtons(code: code, canRun: canRun, run: run)
            }
            .accessibilityAction(named: "Copy code") { ReplyClipboard.copy(code) }
    }
}

struct CodeActionButtons: View {
    let code: String
    let canRun: Bool
    let run: (String) -> Void

    var body: some View {
        Button("Copy", systemImage: "doc.on.doc") { ReplyClipboard.copy(code) }
        if canRun {
            Button("Run in terminal", systemImage: "terminal") { run(code) }
        }
    }
}

@MainActor
enum ReplyClipboard {
    static func copy(_ text: String) {
        #if os(macOS)
        NSPasteboard.general.clearContents()
        NSPasteboard.general.setString(text, forType: .string)
        #else
        UIPasteboard.general.string = text
        #endif
    }
}
