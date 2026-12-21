import QuickLook
import SwiftUI

struct MarkdownDocument: View {
    private let documentBlocks: [Block]

    init(blocks: [Block]) {
        documentBlocks = blocks
    }

    enum Block: Equatable, Sendable {
        case heading(Int, String)
        case paragraph(String)
        case listItem(indent: String, marker: String, text: String)
        case quote(String)
        case code(String)
        case table(header: [String], rows: [[String]])
    }

    var body: some View {
        LazyVStack(alignment: .leading, spacing: Theme.Spacing.sm) {
            ForEach(documentBlocks.indices, id: \.self) { index in
                blockView(documentBlocks[index])
                    .frame(maxWidth: .infinity, alignment: .leading)
            }
        }
        .foregroundStyle(Theme.textPrimary)
        .textSelection(.enabled)
    }

    @ViewBuilder private func blockView(_ block: Block) -> some View {
        switch block {
        case .heading(let level, let title):
            Text(ReplyText.inlineProse(title))
                .font(level == 1 ? .title.bold() : level == 2 ? .title2.bold() : .headline)
                .padding(.top, level <= 2 ? Theme.Spacing.sm : 0)
        case .paragraph(let text):
            Text(ReplyText.inlineProse(text))
        case .listItem(let indent, let marker, let text):
            HStack(alignment: .firstTextBaseline, spacing: Theme.Spacing.sm) {
                Text(indent + marker)
                Text(ReplyText.inlineProse(text))
            }
        case .quote(let text):
            Text(ReplyText.inlineProse(text))
                .foregroundStyle(.secondary)
                .padding(.leading, 12)
                .overlay(alignment: .leading) {
                    Rectangle().fill(Theme.codeBlockBorder).frame(width: 3)
                }
        case .code(let text):
            ScrollView(.horizontal) {
                Text(verbatim: text)
                    .font(Theme.mono)
                    .padding(Theme.Spacing.sm)
            }
            .background(Theme.codeBlockFill)
        case .table(let header, let rows):
            TableBlock(header: header.map(ReplyText.inline), rows: rows.map { $0.map(ReplyText.inline) },
                       widths: header.indices.map { column in
                           rows.reduce(header[column].count) { max($0, $1[column].count) }
                       })
        }
    }

    nonisolated static func blocks(_ text: String) -> [Block] {
        let lines = text.split(omittingEmptySubsequences: false, whereSeparator: \.isNewline).map(String.init)
        var blocks: [Block] = []
        var paragraph: [String] = []
        var code: [String] = []
        var fence: Substring?

        func flushParagraph() {
            if !paragraph.isEmpty {
                blocks.append(.paragraph(paragraph.joined(separator: "\n")))
                paragraph.removeAll()
            }
        }

        var index = 0
        while index < lines.count {
            let line = lines[index]
            let trimmed = line.trimmingCharacters(in: .whitespaces)
            index += 1
            if let opening = fence {
                let closing = trimmed.prefix { $0 == opening.first }
                if closing.count >= opening.count, trimmed.count == closing.count {
                    blocks.append(.code(code.joined(separator: "\n")))
                    code.removeAll()
                    fence = nil
                } else {
                    code.append(line)
                }
                continue
            }
            let marker = trimmed.prefix { $0 == "`" || $0 == "~" }
            if marker.count >= 3, marker.allSatisfy({ $0 == marker.first }) {
                flushParagraph()
                fence = marker
            } else if trimmed.isEmpty {
                flushParagraph()
            } else if let heading = trimmed.wholeMatch(of: #/([#]{1,6})[ \t]+(.*)/#) {
                flushParagraph()
                blocks.append(.heading(heading.1.count, String(heading.2)))
            } else if let item = line.wholeMatch(of: #/([ \t]*)([-*+]|[0-9]{1,9}[.)])[ \t]+(.*)/#) {
                flushParagraph()
                let marker = item.2.count == 1 ? "•" : String(item.2)
                blocks.append(.listItem(indent: String(item.1), marker: marker, text: String(item.3)))
            } else if trimmed.hasPrefix(">") {
                flushParagraph()
                let quote = trimmed.dropFirst()
                blocks.append(.quote(String(quote.hasPrefix(" ") ? quote.dropFirst() : quote)))
            } else if index < lines.count, trimmed.contains("|"), isTableDivider(lines[index]) {
                flushParagraph()
                var table = [tableRow(line), tableRow(lines[index])]
                index += 1
                while index < lines.count, lines[index].contains("|"),
                      !lines[index].trimmingCharacters(in: .whitespaces).hasPrefix("```"),
                      !lines[index].trimmingCharacters(in: .whitespaces).hasPrefix("~~~") {
                    table.append(tableRow(lines[index]))
                    index += 1
                }
                for block in ReplyMarkdown.blocks(table.joined(separator: "\n")) {
                    switch block {
                    case .text(let text): blocks.append(.paragraph(text))
                    case .table(let header, let rows): blocks.append(.table(header: header, rows: rows))
                    }
                }
            } else {
                paragraph.append(line)
            }
        }
        flushParagraph()
        if fence != nil { blocks.append(.code(code.joined(separator: "\n"))) }
        return blocks
    }

    nonisolated private static func tableRow(_ line: String) -> String {
        var row = line.trimmingCharacters(in: .whitespaces)
        if !row.hasPrefix("|") { row = "|" + row }
        if !row.hasSuffix("|") { row += "|" }
        return row
    }

    nonisolated private static func isTableDivider(_ line: String) -> Bool {
        tableRow(line).dropFirst().dropLast().split(separator: "|", omittingEmptySubsequences: false)
            .allSatisfy { cell in
                cell.trimmingCharacters(in: .whitespaces).wholeMatch(of: #/:?-+:?/#) != nil
            } && line.contains("-")
    }
}

/// Keeps the parsed blocks when surrounding controls update.
struct DeferredMarkdownDocument: View {
    let text: String
    @State private var parsed: (text: String, blocks: [MarkdownDocument.Block])?

    var body: some View {
        Group {
            if let parsed {
                MarkdownDocument(blocks: parsed.blocks)
            } else {
                ProgressView()
            }
        }
        .task(id: text) {
            guard parsed?.text != text else { return }
            let source = text
            let blocks = await Task.detached {
                MarkdownDocument.blocks(source)
            }.value
            guard !Task.isCancelled else { return }
            parsed = (source, blocks)
        }
    }
}

enum FilePreviewRoute {
    case markdown, quickLook

    init(_ url: URL) {
        self = FileKind.of(name: url.lastPathComponent) == .markdown ? .markdown : .quickLook
    }

    static func mentionedPath(for url: URL) -> String? {
        if let path = FileMention.path(of: url) { return path }
        guard url.scheme == nil || url.isFileURL, url.host == nil || url.host == "",
              FilePreviewRoute(url) == .markdown, !url.path.isEmpty else { return nil }
        return url.path
    }
}

struct DocumentFilePreview: ViewModifier {
    @Environment(\.textSizing) private var textSizing
    @Binding var file: URL?

    func body(content: Content) -> some View {
        content
            .quickLookPreview(selection(for: .quickLook))
            .sheet(item: Binding(
                get: { selection(for: .markdown).wrappedValue.map(MarkdownFile.init(url:)) },
                set: { selection(for: .markdown).wrappedValue = $0?.url }
            )) { file in
                MarkdownFileSheet(url: file.url)
                    .carryingTextSize(textSizing)
            }
    }

    private func selection(for route: FilePreviewRoute) -> Binding<URL?> {
        Binding(
            get: { file.flatMap { FilePreviewRoute($0) == route ? $0 : nil } },
            set: { url in
                if let url { file = url }
                else if let file, FilePreviewRoute(file) == route { self.file = nil }
            }
        )
    }

    private struct MarkdownFile: Identifiable {
        let url: URL
        var id: URL { url }
    }
}

private struct MarkdownFileSheet: View {
    let url: URL
    @Environment(\.dismiss) private var dismiss
    @State private var document: [MarkdownDocument.Block]?
    @State private var failure: String?

    var body: some View {
        NavigationStack {
            Group {
                if let document {
                    ScrollView {
                        MarkdownDocument(blocks: document)
                            .frame(maxWidth: Theme.readingWidth, alignment: .leading)
                            .padding(Theme.Spacing.lg)
                            .frame(maxWidth: .infinity)
                    }
                } else if let failure {
                    ContentUnavailableView("Couldn't open Markdown", systemImage: "doc", description: Text(failure))
                } else {
                    ProgressView()
                }
            }
            .navigationTitle(url.lastPathComponent)
            .toolbar {
                ToolbarItem { ShareLink(item: url) }
                ToolbarItem(placement: .confirmationAction) { Button("Done") { dismiss() } }
            }
            #if os(macOS)
            .macSheet(width: 760, height: 640)
            #else
            .navigationBarTitleDisplayMode(.inline)
            #endif
        }
        .task(id: url) {
            let url = url
            do {
                document = try await Task.detached {
                    let data = try Data(contentsOf: url)
                    return MarkdownDocument.blocks(String(decoding: data, as: UTF8.self))
                }.value
            } catch {
                failure = error.localizedDescription
            }
        }
    }
}
