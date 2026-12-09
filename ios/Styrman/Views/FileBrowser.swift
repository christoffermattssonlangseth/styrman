// A read-only browser for the Mac's files: a folder at a time (breadcrumb, folders
// first, sort, filter, git badges) and a viewer for what's in them (code, Markdown,
// images, PDFs, CSV). Opened from a session's Files (at its folder) or from the
// list's menu (at the home). The Mac decides what may be seen (see `files.rs`).

import PDFKit
import SwiftUI
import UIKit

struct FileBrowserView: View {
    @Environment(DaemonConnection.self) private var connection
    /// Where to start: a folder's path, or empty for the home (or first workspace).
    let start: String
    /// The session's folder: "Ask about this" names files relative to it.
    var sessionFolder: String?
    /// Puts a mention of a file in the session's message box (nil: no session).
    var onAsk: ((String) -> Void)?
    var fixture: FileListing?

    enum Sort: String { case name, date }

    @State private var listing: FileListing?
    @State private var path: String?
    @State private var failed: String?
    @State private var loading = false
    @State private var loadingMore = false
    @State private var filter = ""
    @AppStorage("files.sort") private var sort = Sort.name
    @AppStorage("files.hidden") private var showHidden = false

    var body: some View {
        List {
            if let listing {
                Section {
                    ForEach(shown(listing)) { entry in
                        row(entry, in: listing)
                    }
                    if listing.more && filter.isEmpty {
                        Button {
                            Task { await loadMore() }
                        } label: {
                            HStack {
                                Text("Show more (\(listing.total - listing.entries.count) left)")
                                if loadingMore { Spacer(); ProgressView() }
                            }
                        }
                        .disabled(loadingMore)
                    }
                } header: {
                    breadcrumb(listing).textCase(nil)
                } footer: {
                    footer(listing)
                }
            }
        }
        .listStyle(.insetGrouped)
        .scrollContentBackground(.hidden)
        .background(Theme.canvas)
        .overlay { overlay }
        .searchable(text: $filter, placement: .navigationBarDrawer(displayMode: .automatic), prompt: "Filter")
        .refreshable { await load(path ?? start) }
        .navigationTitle(title)
        .navigationBarTitleDisplayMode(.inline)
        .toolbar {
            ToolbarItem(placement: .primaryAction) {
                Menu {
                    Picker("Sort", selection: $sort) {
                        Label("Name", systemImage: "textformat").tag(Sort.name)
                        Label("Date modified", systemImage: "clock").tag(Sort.date)
                    }
                    Toggle(isOn: $showHidden) { Label("Show hidden files", systemImage: "eye") }
                    if let listing {
                        Button { UIPasteboard.general.string = listing.path } label: {
                            Label("Copy path", systemImage: "doc.on.clipboard")
                        }
                    }
                } label: { Image(systemName: "line.3.horizontal.decrease.circle") }
                    .accessibilityLabel("Sort and show")
            }
        }
        .onChange(of: showHidden) { _, _ in Task { await load(path ?? start) } }
        .task {
            if let fixture { listing = fixture; path = fixture.path; return }
            guard listing == nil else { return }
            await load(start)
        }
    }

    private var title: String {
        guard let listing else { return "Files" }
        if listing.path == listing.home { return "Home" }
        return (listing.path as NSString).lastPathComponent
    }

    @ViewBuilder private var overlay: some View {
        if let failed, listing == nil {
            ContentUnavailableView {
                Label("Can't show this folder", systemImage: "folder.badge.minus")
            } description: {
                Text(failed)
            } actions: {
                Button("Try again") { Task { await load(path ?? start) } }
            }
        } else if listing == nil {
            ProgressView()
        } else if let listing, shown(listing).isEmpty {
            ContentUnavailableView(filter.isEmpty ? "Empty folder" : "No matches",
                                   systemImage: filter.isEmpty ? "folder" : "magnifyingglass")
        }
    }

    private func shown(_ listing: FileListing) -> [FileEntry] {
        let f = filter.trimmingCharacters(in: .whitespaces)
        let entries = f.isEmpty ? listing.entries : listing.entries.filter { $0.name.localizedCaseInsensitiveContains(f) }
        return entries.sorted { a, b in
            if a.isDir != b.isDir { return a.isDir }
            switch sort {
            case .name: return a.name.localizedStandardCompare(b.name) == .orderedAscending
            case .date: return a.modifiedMs > b.modifiedMs
            }
        }
    }

    @ViewBuilder private func row(_ entry: FileEntry, in listing: FileListing) -> some View {
        let full = (listing.path as NSString).appendingPathComponent(entry.name)
        let label = FileRow(entry: entry)
        if entry.isDir && !entry.isBlocked {
            Button { Task { await load(full) } } label: { label }
                .buttonStyle(.plain)
                .contextMenu { copyPath(full) }
        } else if entry.isBlocked || entry.kind == .other {
            label.opacity(0.6)
                .contextMenu { copyPath(full) }
        } else {
            NavigationLink {
                FileViewer(path: full, sessionFolder: sessionFolder, onAsk: onAsk)
            } label: { label }
                .contextMenu {
                    if let onAsk {
                        Button { onAsk(FileReference.mention(full, sessionFolder: sessionFolder)) } label: {
                            Label("Ask about this", systemImage: "text.bubble")
                        }
                    }
                    copyPath(full)
                }
        }
    }

    private func copyPath(_ full: String) -> some View {
        Button { UIPasteboard.general.string = full } label: { Label("Copy path", systemImage: "doc.on.clipboard") }
    }

    /// The path from the top you may browse down to here; each part goes back there.
    private func breadcrumb(_ listing: FileListing) -> some View {
        let parts = Self.crumbs(path: listing.path, root: listing.root, home: listing.home)
        return ScrollViewReader { proxy in
            ScrollView(.horizontal, showsIndicators: false) {
                HStack(spacing: 4) {
                    ForEach(Array(parts.enumerated()), id: \.offset) { i, part in
                        if i > 0 {
                            Image(systemName: "chevron.compact.right").foregroundStyle(.tertiary)
                        }
                        Button(part.name) { Task { await load(part.path) } }
                            .buttonStyle(.plain)
                            .fontWeight(i == parts.count - 1 ? .semibold : .regular)
                            .foregroundStyle(i == parts.count - 1 ? Theme.textPrimary : Theme.textSecondary)
                            .disabled(i == parts.count - 1)
                            .id(i)
                    }
                }
                .font(.footnote)
                .padding(.vertical, 2)
            }
            .onAppear { proxy.scrollTo(parts.count - 1, anchor: .trailing) }
            .onChange(of: listing.path) { _, _ in proxy.scrollTo(parts.count - 1, anchor: .trailing) }
        }
    }

    static func crumbs(path: String, root: String, home: String) -> [(name: String, path: String)] {
        let top = root.isEmpty ? path : root
        var out = [(name: top == home ? "Home" : (top as NSString).lastPathComponent, path: top)]
        guard path.hasPrefix(top), path != top else { return out }
        var at = top
        for part in path.dropFirst(top.count).split(separator: "/") {
            at = (at as NSString).appendingPathComponent(String(part))
            out.append((name: String(part), path: at))
        }
        return out
    }

    @ViewBuilder private func footer(_ listing: FileListing) -> some View {
        let count = listing.total == 1 ? "1 item" : "\(listing.total) items"
        let branch = listing.gitBranch.map { " · on \($0)" } ?? ""
        VStack(alignment: .leading, spacing: 4) {
            Text(count + branch)
            if listing.truncated {
                Text("A very big folder: only part of it is listed.")
            }
            if let failed {
                Text(failed).foregroundStyle(Theme.error)
            }
        }
    }

    private func load(_ target: String) async {
        guard fixture == nil else { return }
        loading = true
        defer { loading = false }
        do {
            let l = try await connection.listFiles(target, hidden: showHidden)
            withAnimation(Theme.Motion.snappy) {
                listing = l
                path = l.path
                failed = nil
            }
        } catch {
            failed = error.localizedDescription
        }
    }

    private func loadMore() async {
        guard let listing else { return }
        loadingMore = true
        defer { loadingMore = false }
        do {
            let next = try await connection.listFiles(listing.path, hidden: showHidden, offset: listing.entries.count)
            var merged = listing
            merged.entries += next.entries
            merged.more = next.more
            self.listing = merged
        } catch {
            failed = error.localizedDescription
        }
    }
}

/// One file or folder in the browser.
struct FileRow: View {
    let entry: FileEntry

    var body: some View {
        HStack(spacing: 12) {
            Image(systemName: entry.symbol)
                .font(.body)
                .foregroundStyle(entry.isDir ? Theme.textPrimary : Theme.textSecondary)
                .frame(width: 32, height: 32)
                .background(Theme.codeFill, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
            VStack(alignment: .leading, spacing: 2) {
                Text(entry.name)
                    .font(.subheadline.weight(entry.isDir ? .medium : .regular))
                    .foregroundStyle(Theme.textPrimary)
                    .lineLimit(1).truncationMode(.middle)
                Text(detail).font(.caption).foregroundStyle(Theme.textSecondary).lineLimit(1)
            }
            Spacer(minLength: 0)
            if let git = entry.git { GitBadge(mark: git) }
            if entry.isDir && !entry.isBlocked {
                Image(systemName: "chevron.right").font(.caption.weight(.semibold)).foregroundStyle(.tertiary)
            }
        }
        .contentShape(Rectangle())
        .accessibilityElement(children: .combine)
    }

    private var detail: String {
        if entry.isBlocked { return "Not shown for safety" }
        let when = entry.modifiedMs > 0 ? entry.modified.formatted(.relative(presentation: .named)) : ""
        guard !entry.isDir else { return when }
        let size = ByteCountFormatter.string(fromByteCount: entry.size, countStyle: .file)
        return when.isEmpty ? size : "\(size) · \(when)"
    }
}

struct GitBadge: View {
    let mark: FileEntry.GitMark

    var body: some View {
        let (letter, color, label): (String, Color, String) = switch mark {
        case .modified: ("M", Theme.attention, "Modified")
        case .new: ("N", Theme.diffAdded, "New")
        case .ignored: ("I", Theme.textSecondary, "Ignored by git")
        }
        Text(letter)
            .font(.caption2.weight(.bold).monospaced())
            .foregroundStyle(color)
            .frame(width: 18, height: 18)
            .background(color.opacity(0.14), in: RoundedRectangle(cornerRadius: 4, style: .continuous))
            .accessibilityLabel(label)
    }
}

// MARK: - Viewer

struct FileViewer: View {
    @Environment(DaemonConnection.self) private var connection
    let path: String
    var sessionFolder: String?
    var onAsk: ((String) -> Void)?
    var fixture: FileContent?

    @State private var content: FileContent?
    @State private var failed: String?
    @State private var loadingMore = false
    @State private var shareURL: URL?

    private var name: String { (path as NSString).lastPathComponent }

    var body: some View {
        Group {
            if let content {
                VStack(spacing: 0) {
                    if content.partial { partialNote(content) }
                    FileBody(content: content, loadMore: content.kind.isTextual && content.partial && content.offset == 0
                             && Int64(content.data.count) < content.size ? { Task { await more() } } : nil,
                             loadingMore: loadingMore)
                }
            } else if let failed {
                ContentUnavailableView {
                    Label(failed.contains("safety") ? "Not shown for safety" : "Can't open \(name)",
                          systemImage: failed.contains("safety") ? "lock.doc" : "exclamationmark.triangle")
                } description: { Text(failed) }
            } else {
                ProgressView().frame(maxWidth: .infinity, maxHeight: .infinity)
            }
        }
        .background(Theme.canvas)
        .navigationTitle(name)
        .navigationBarTitleDisplayMode(.inline)
        .toolbar {
            ToolbarItemGroup(placement: .primaryAction) {
                if let shareURL {
                    ShareLink(item: shareURL) { Image(systemName: "square.and.arrow.up") }
                        .accessibilityLabel("Share")
                }
                Menu {
                    if let onAsk {
                        Button { onAsk(FileReference.mention(path, sessionFolder: sessionFolder)) } label: {
                            Label("Ask about this", systemImage: "text.bubble")
                        }
                    }
                    Button { UIPasteboard.general.string = path } label: {
                        Label("Copy path", systemImage: "doc.on.clipboard")
                    }
                } label: { Image(systemName: "ellipsis.circle") }
                    .accessibilityLabel("More")
            }
        }
        .task {
            if let fixture { content = fixture; shareURL = Self.temporaryCopy(fixture); return }
            guard content == nil else { return }
            do {
                let c = try await connection.readFile(path)
                content = c
                shareURL = Self.temporaryCopy(c)
            } catch {
                failed = error.localizedDescription
            }
        }
    }

    private func partialNote(_ c: FileContent) -> some View {
        let shown = ByteCountFormatter.string(fromByteCount: c.offset + Int64(c.data.count), countStyle: .file)
        let all = ByteCountFormatter.string(fromByteCount: c.size, countStyle: .file)
        return Label("Partial: the first \(shown) of \(all)", systemImage: "scissors")
            .font(.caption)
            .foregroundStyle(Theme.attention)
            .frame(maxWidth: .infinity, alignment: .leading)
            .padding(.horizontal, Theme.Spacing.lg)
            .padding(.vertical, Theme.Spacing.sm)
            .background(Theme.attention.opacity(0.1))
    }

    /// The next chunk of a long text file, added to what's shown.
    private func more() async {
        guard let c = content else { return }
        loadingMore = true
        defer { loadingMore = false }
        do {
            let next = try await connection.readFile(path, offset: c.offset + Int64(c.data.count))
            var merged = c
            merged.data += next.data
            merged.partial = next.partial
            content = merged
        } catch {
            failed = error.localizedDescription
        }
    }

    /// A copy under the file's own name, for Share (Save to Files, AirDrop…).
    static func temporaryCopy(_ c: FileContent) -> URL? {
        let dir = FileManager.default.temporaryDirectory.appending(path: "browsed").appending(path: UUID().uuidString)
        let safe = (c.name as NSString).lastPathComponent
        let url = dir.appending(path: safe.isEmpty || safe == ".." ? "file" : safe)
        do {
            try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
            try c.data.write(to: url)
            return url
        } catch {
            return nil
        }
    }
}

extension FileKind {
    var isTextual: Bool { [.markdown, .csv, .code, .text].contains(self) }
}

/// A file's contents, shown by kind.
struct FileBody: View {
    let content: FileContent
    var loadMore: (() -> Void)?
    var loadingMore = false

    var body: some View {
        switch content.kind {
        case .markdown:
            ScrollView {
                VStack(alignment: .leading) {
                    MarkdownDocument(text: content.text)
                    moreButton
                }
                .frame(maxWidth: Theme.readingWidth, alignment: .leading)
                .padding(Theme.Spacing.lg)
                .frame(maxWidth: .infinity)
            }
        case .csv:
            ScrollView {
                VStack(alignment: .leading) {
                    CSVTable(text: content.text, separator: content.name.lowercased().hasSuffix(".tsv") ? "\t" : ",")
                    moreButton
                }
                .padding(Theme.Spacing.lg)
                .frame(maxWidth: .infinity, alignment: .leading)
            }
        case .code, .text:
            ScrollView([.vertical, .horizontal]) {
                VStack(alignment: .leading) {
                    Text(SyntaxColor.highlight(content.text, name: content.name))
                        .font(.system(.footnote, design: .monospaced))
                        .foregroundStyle(Theme.textPrimary)
                        .textSelection(.enabled)
                        .fixedSize()
                    moreButton
                }
                .padding(Theme.Spacing.lg)
            }
        case .image:
            if let image = UIImage(data: content.data) {
                ZoomableImage(image: image).ignoresSafeArea(edges: .bottom)
            } else {
                unsupported
            }
        case .pdf:
            PDFKitView(data: content.data).ignoresSafeArea(edges: .bottom)
        case .other:
            unsupported
        }
    }

    @ViewBuilder private var moreButton: some View {
        if let loadMore {
            Button(action: loadMore) {
                HStack { Text("Show more"); if loadingMore { ProgressView() } }
            }
            .buttonStyle(StyrmanSecondaryButtonStyle())
            .disabled(loadingMore)
            .padding(.top, Theme.Spacing.md)
        }
    }

    private var unsupported: some View {
        ContentUnavailableView("Can't show this kind of file here", systemImage: "doc.questionmark",
                               description: Text("Share it to open it in another app."))
    }
}

/// A Markdown file: headings as headings, lists with bullets, the rest as a reply's
/// text is drawn (inline styles, code and tables).
struct MarkdownDocument: View {
    let text: String

    enum Block: Equatable {
        case heading(Int, String)
        case body(String)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: Theme.Spacing.md) {
            ForEach(Array(Self.blocks(text).enumerated()), id: \.offset) { _, block in
                switch block {
                case .heading(let level, let title):
                    Text((try? AttributedString(markdown: title)) ?? AttributedString(title))
                        .font(level == 1 ? .title.bold() : level == 2 ? .title2.bold() : .headline)
                        .foregroundStyle(Theme.textPrimary)
                        .padding(.top, level <= 2 ? Theme.Spacing.sm : 0)
                        .frame(maxWidth: .infinity, alignment: .leading)
                case .body(let body):
                    ReplyText(raw: body, selectable: true)
                }
            }
        }
    }

    /// Headings split the text; list markers become bullets. Code blocks are left alone.
    static func blocks(_ text: String) -> [Block] {
        var blocks: [Block] = []
        var lines: [String] = []
        var fenced = false
        func flush() {
            let body = lines.joined(separator: "\n").trimmingCharacters(in: .newlines)
            if !body.trimmingCharacters(in: .whitespaces).isEmpty { blocks.append(.body(body)) }
            lines = []
        }
        for line in text.components(separatedBy: "\n") {
            let trimmed = line.trimmingCharacters(in: .whitespaces)
            if trimmed.hasPrefix("```") { fenced.toggle() }
            if !fenced, trimmed.hasPrefix("#") {
                let level = trimmed.prefix { $0 == "#" }.count
                let rest = trimmed.dropFirst(level)
                if level <= 6, rest.first == " " {
                    flush()
                    blocks.append(.heading(level, rest.trimmingCharacters(in: .whitespaces)))
                    continue
                }
            }
            if !fenced, let m = line.firstMatch(of: /^(\s*)[-*+] (.*)$/) {
                lines.append("\(m.1)• \(m.2)")
            } else {
                lines.append(line)
            }
        }
        flush()
        return blocks
    }
}

/// A CSV (or TSV) file as a table: the first rows, the first line as the header.
struct CSVTable: View {
    let text: String
    var separator: Character = ","
    static let maxRows = 300

    var body: some View {
        let rows = Self.parse(text, separator: separator, limit: Self.maxRows + 1)
        if let header = rows.first {
            let body = Array(rows.dropFirst().prefix(Self.maxRows))
            let columns = rows.map(\.count).max() ?? 0
            let pad = { (r: [String]) in r + Array(repeating: "", count: max(0, columns - r.count)) }
            let widths = (0..<columns).map { k in rows.map { k < $0.count ? $0[k].count : 0 }.max() ?? 0 }
            VStack(alignment: .leading, spacing: Theme.Spacing.sm) {
                TableBlock(header: pad(header).map { AttributedString($0) },
                           rows: body.map { pad($0).map { AttributedString($0) } },
                           widths: widths)
                if rows.count > Self.maxRows {
                    Text("The first \(Self.maxRows) rows.").font(.caption).foregroundStyle(Theme.textSecondary)
                }
            }
        }
    }

    /// Rows of fields, with quoted fields ("a, b" and "" for a quote).
    static func parse(_ text: String, separator: Character = ",", limit: Int = .max) -> [[String]] {
        var rows: [[String]] = []
        var row: [String] = []
        var field = ""
        var quoted = false
        var chars = text.makeIterator()
        while let c = chars.next() {
            if quoted {
                if c == "\"" {
                    if let n = chars.next() {
                        if n == "\"" { field.append("\"") } else {
                            quoted = false
                            if n == separator { row.append(field); field = "" }
                            else if n == "\n" || n == "\r\n" { row.append(field); field = ""; rows.append(row); row = [] }
                            else { field.append(n) }
                        }
                    } else { quoted = false }
                } else {
                    field.append(c)
                }
            } else if c == "\"" && field.isEmpty {
                quoted = true
            } else if c == separator {
                row.append(field); field = ""
            } else if c == "\n" || c == "\r\n" {
                row.append(field); field = ""; rows.append(row); row = []
            } else if c != "\r" {
                field.append(c)
            }
            if rows.count >= limit { return rows }
        }
        if !field.isEmpty || !row.isEmpty { row.append(field); rows.append(row) }
        return rows
    }
}

/// An image you can pinch and double-tap to zoom.
struct ZoomableImage: UIViewRepresentable {
    let image: UIImage

    func makeUIView(context: Context) -> UIScrollView {
        let scroll = UIScrollView()
        scroll.delegate = context.coordinator
        scroll.maximumZoomScale = 8
        scroll.minimumZoomScale = 1
        scroll.showsVerticalScrollIndicator = false
        scroll.showsHorizontalScrollIndicator = false
        let view = UIImageView(image: image)
        view.contentMode = .scaleAspectFit
        view.translatesAutoresizingMaskIntoConstraints = false
        scroll.addSubview(view)
        NSLayoutConstraint.activate([
            view.widthAnchor.constraint(equalTo: scroll.frameLayoutGuide.widthAnchor),
            view.heightAnchor.constraint(equalTo: scroll.frameLayoutGuide.heightAnchor),
            view.leadingAnchor.constraint(equalTo: scroll.contentLayoutGuide.leadingAnchor),
            view.trailingAnchor.constraint(equalTo: scroll.contentLayoutGuide.trailingAnchor),
            view.topAnchor.constraint(equalTo: scroll.contentLayoutGuide.topAnchor),
            view.bottomAnchor.constraint(equalTo: scroll.contentLayoutGuide.bottomAnchor),
        ])
        context.coordinator.imageView = view
        let tap = UITapGestureRecognizer(target: context.coordinator, action: #selector(Coordinator.doubleTap(_:)))
        tap.numberOfTapsRequired = 2
        scroll.addGestureRecognizer(tap)
        return scroll
    }

    func updateUIView(_ view: UIScrollView, context: Context) {
        context.coordinator.imageView?.image = image
    }

    func makeCoordinator() -> Coordinator { Coordinator() }

    final class Coordinator: NSObject, UIScrollViewDelegate {
        weak var imageView: UIImageView?
        func viewForZooming(in scrollView: UIScrollView) -> UIView? { imageView }
        @objc func doubleTap(_ g: UITapGestureRecognizer) {
            guard let scroll = g.view as? UIScrollView else { return }
            scroll.setZoomScale(scroll.zoomScale > 1 ? 1 : 3, animated: true)
        }
    }
}

struct PDFKitView: UIViewRepresentable {
    let data: Data

    func makeUIView(context: Context) -> PDFView {
        let view = PDFView()
        view.autoScales = true
        view.backgroundColor = .clear
        view.document = PDFDocument(data: data)
        return view
    }

    func updateUIView(_ view: PDFView, context: Context) {}
}

// MARK: - Syntax colouring

/// Cheap colouring for source code: comments, strings, numbers and keywords by
/// pattern. Not a parser: good enough to read by, and skipped for big files.
enum SyntaxColor {
    struct Language {
        var keywords: Set<String>
        var lineComment: String?
        var blockComments = true
    }

    static let maxLength = 120_000

    private static let cLike: Set<String> = [
        "if", "else", "for", "while", "do", "return", "break", "continue", "switch", "case", "default",
        "true", "false", "null", "nil", "let", "var", "const", "func", "fn", "function", "class", "struct",
        "enum", "impl", "trait", "pub", "use", "import", "from", "export", "static", "self", "Self", "this",
        "new", "try", "catch", "throw", "throws", "async", "await", "match", "mut", "mod", "type",
        "interface", "extends", "implements", "private", "public", "protected", "guard", "in", "where",
        "package", "go", "defer", "int", "void", "char", "bool", "float", "double", "unsafe", "dyn", "override",
        "init", "extension", "protocol", "some", "any", "final", "loop", "crate", "super", "as",
    ]
    private static let scripting: Set<String> = [
        "if", "elif", "else", "for", "while", "in", "not", "and", "or", "return", "def", "class", "import",
        "from", "as", "with", "try", "except", "finally", "raise", "True", "False", "None", "lambda", "yield",
        "pass", "break", "continue", "then", "fi", "do", "done", "case", "esac", "function", "local", "export",
        "end", "begin", "module", "require", "nil", "self", "async", "await", "is", "global",
    ]

    static func language(for ext: String) -> Language? {
        switch ext.lowercased() {
        case "rs", "swift", "c", "h", "cc", "cpp", "hpp", "m", "mm", "java", "kt", "kts", "go", "js", "jsx",
             "ts", "tsx", "mjs", "cjs", "cs", "scala", "dart", "zig", "php", "proto", "gradle", "groovy":
            return Language(keywords: cLike, lineComment: "//")
        case "py", "rb", "sh", "bash", "zsh", "fish", "r", "jl", "pl", "ex", "exs", "nix", "mk", "cmake":
            return Language(keywords: scripting, lineComment: "#", blockComments: false)
        case "toml", "yaml", "yml", "ini", "cfg", "conf", "properties", "gitignore", "dockerignore":
            return Language(keywords: ["true", "false", "null", "yes", "no"], lineComment: "#", blockComments: false)
        case "sql":
            return Language(keywords: ["select", "from", "where", "insert", "into", "update", "delete", "create",
                                       "table", "join", "on", "and", "or", "not", "null", "values", "set",
                                       "group", "by", "order", "limit", "as", "SELECT", "FROM", "WHERE",
                                       "INSERT", "INTO", "UPDATE", "DELETE", "CREATE", "TABLE", "JOIN", "ON",
                                       "AND", "OR", "NOT", "NULL", "VALUES", "SET", "GROUP", "BY", "ORDER",
                                       "LIMIT", "AS"], lineComment: "--")
        case "lua", "hs":
            return Language(keywords: scripting, lineComment: "--", blockComments: false)
        case "json", "css", "scss", "less":
            return Language(keywords: ["true", "false", "null"], lineComment: nil)
        default:
            return nil
        }
    }

    static func highlight(_ text: String, name: String) -> AttributedString {
        var plain = AttributedString(text)
        let ext = (name as NSString).pathExtension
        guard text.utf16.count <= maxLength, let lang = language(for: ext) else { return plain }
        let ns = text as NSString
        let all = NSRange(location: 0, length: ns.length)
        // Comments and strings first; a later match inside an earlier one is skipped.
        var taken = IndexSet()
        var spans: [(NSRange, Color)] = []
        func mark(_ pattern: String, _ color: Color, options: NSRegularExpression.Options = []) {
            guard let re = try? NSRegularExpression(pattern: pattern, options: options) else { return }
            for m in re.matches(in: text, range: all) {
                let r = m.range
                guard r.length > 0, !taken.intersects(integersIn: r.location..<(r.location + r.length)) else { continue }
                taken.insert(integersIn: r.location..<(r.location + r.length))
                spans.append((r, color))
            }
        }
        let comment = Theme.textSecondary
        if let line = lang.lineComment {
            // A line comment: the marker at a line's start or after a space (not inside a URL).
            mark("(?:^|(?<=\\s))" + NSRegularExpression.escapedPattern(for: line) + ".*$", comment,
                 options: .anchorsMatchLines)
        }
        if lang.blockComments { mark("/\\*[\\s\\S]*?\\*/", comment) }
        mark("\"(?:[^\"\\\\\\n]|\\\\.)*\"|'(?:[^'\\\\\\n]|\\\\.)*'", Theme.diffAdded)
        mark("\\b\\d+(?:\\.\\d+)?\\b", Theme.attention)
        if !lang.keywords.isEmpty {
            let words = lang.keywords.map(NSRegularExpression.escapedPattern(for:)).joined(separator: "|")
            mark("\\b(?:" + words + ")\\b", Color(red: 0.55, green: 0.33, blue: 0.85))
        }
        for (r, color) in spans {
            guard let range = Range(r, in: text),
                  let lo = AttributedString.Index(range.lowerBound, within: plain),
                  let hi = AttributedString.Index(range.upperBound, within: plain) else { continue }
            plain[lo..<hi].foregroundColor = color
        }
        return plain
    }
}

// MARK: - Machines

/// Files from the list's menu: each Mac's home (straight there with one Mac).
struct FilesMachinesSheet: View {
    @Environment(Machines.self) private var machines
    @Environment(\.dismiss) private var dismiss

    var body: some View {
        let connected = machines.all.filter { $0.state == .connected || $0.isDemo }
        NavigationStack {
            Group {
                if connected.count == 1, let only = connected.first {
                    FileBrowserView(start: "").environment(only)
                } else {
                    List {
                        ForEach(machines.all, id: \.credentials?.deviceId) { machine in
                            if machine.state == .connected || machine.isDemo {
                                NavigationLink {
                                    FileBrowserView(start: "").environment(machine)
                                } label: {
                                    Label(machine.host.isEmpty ? "This machine" : machine.host, systemImage: "desktopcomputer")
                                }
                            } else {
                                Label {
                                    Text(machine.host.isEmpty ? "This machine" : machine.host)
                                    Text("Not connected")
                                } icon: { Image(systemName: "wifi.slash") }
                                    .foregroundStyle(Theme.textSecondary)
                            }
                        }
                    }
                    .navigationTitle("Files")
                    .navigationBarTitleDisplayMode(.inline)
                }
            }
            .toolbar {
                ToolbarItem(placement: .confirmationAction) { Button("Done") { dismiss() } }
            }
        }
    }
}
